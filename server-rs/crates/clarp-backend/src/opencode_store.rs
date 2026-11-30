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
//! along the first time it starts a tool ([`seed`]): a copy of the shared database that keeps only
//! the agent's session and the sessions started from it.

use rusqlite::{Connection, OpenFlags, params};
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
    /// Nothing to take along: no session yet, or no shared database. OpenCode makes the
    /// agent's database itself at its first start.
    Nothing,
    /// The agent's database was made from the shared one, with these sessions of it.
    Made { sessions: usize },
}

/// Makes the agent's database from the shared one (`shared`) when it has none yet and has a
/// session (`session`) to go on with: a consistent copy of the shared database (`VACUUM INTO`,
/// which reads while OpenCode's servers write), from which every session but `session` and those
/// started from it is removed, with everything of theirs. Accounts, logins, projects and
/// OpenCode's own records of its migrations stay as they are.
///
/// The copy is made beside the agent's database and linked into place only when it is whole, so a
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
    if session.is_empty() || !shared.is_file() {
        return Ok(Seeded::Nothing);
    }
    let part = dir.join(format!(".{FILE}.seed-{}", std::process::id()));
    let _ = std::fs::remove_file(&part);
    let made = copy(shared, &part).and_then(|()| keep_only(&part, session));
    let placed = made.and_then(|sessions| {
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600))
            .map_err(|why| why.to_string())?;
        match std::fs::hard_link(&part, &target) {
            Ok(()) => Ok(Seeded::Made { sessions }),
            Err(why) if why.kind() == std::io::ErrorKind::AlreadyExists => Ok(Seeded::There),
            Err(why) => Err(format!("{}: {why}", target.display())),
        }
    });
    let _ = std::fs::remove_file(&part);
    placed
}

fn copy(shared: &Path, to: &Path) -> Result<(), String> {
    let db = Connection::open_with_flags(shared, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|why| format!("{}: {why}", shared.display()))?;
    db.busy_timeout(Duration::from_secs(30))
        .map_err(|why| why.to_string())?;
    db.execute("VACUUM INTO ?1", params![to.to_string_lossy()])
        .map_err(|why| format!("copying {}: {why}", shared.display()))?;
    Ok(())
}

/// Removes from the copy every session but `session` and those started from it, and everything
/// of theirs: each table's rows of another session, by its `session_id`, and OpenCode's events of
/// another session. Says how many sessions are kept.
fn keep_only(path: &Path, session: &str) -> Result<usize, String> {
    let db = Connection::open(path).map_err(|why| why.to_string())?;
    let run = |sql: &str| db.execute_batch(sql).map_err(|why| format!("{sql}: {why}"));
    run("PRAGMA foreign_keys = ON; CREATE TEMP TABLE keep (id TEXT PRIMARY KEY);")?;
    db.execute("INSERT INTO keep VALUES (?1)", [session])
        .map_err(|why| why.to_string())?;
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
                        "INSERT OR IGNORE INTO keep SELECT id FROM \"{table}\" \
                         WHERE parent_id IN (SELECT id FROM keep)"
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
        if columns.iter().any(|c| c == "session_id") {
            run(&format!(
                "DELETE FROM \"{table}\" WHERE session_id NOT IN (SELECT id FROM keep)"
            ))?;
        }
    }
    for table in ["session", "session_v2"] {
        if has(table, "id") {
            run(&format!(
                "DELETE FROM \"{table}\" WHERE id NOT IN (SELECT id FROM keep)"
            ))?;
        }
    }
    // OpenCode's events are filed by the session they are of.
    for table in ["event", "event_sequence"] {
        if has(table, "aggregate_id") {
            run(&format!(
                "DELETE FROM \"{table}\" WHERE aggregate_id LIKE 'ses%' \
                 AND aggregate_id NOT IN (SELECT id FROM keep)"
            ))?;
        }
    }
    let kept = if has("session", "id") {
        db.query_row("SELECT count(*) FROM session", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|why| why.to_string())?
    } else {
        0
    };
    run("DROP TABLE temp.keep; VACUUM;")?;
    Ok(usize::try_from(kept).unwrap_or(0))
}

/// Each table of the database with its columns.
fn tables(db: &Connection) -> Result<Vec<(String, Vec<String>)>, String> {
    let names: Vec<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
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
                .prepare(&format!("PRAGMA table_info(\"{name}\")"))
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
             INSERT INTO project VALUES ('p');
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
        assert_eq!(ids(&db, "SELECT id FROM message ORDER BY id"), ["ma", "ma1"]);
        assert_eq!(ids(&db, "SELECT id FROM part"), ["pa"]);
        assert_eq!(ids(&db, "SELECT id FROM event"), ["ea"]);
        assert_eq!(ids(&db, "SELECT value FROM credential"), ["kept"]);
        assert_eq!(ids(&db, "SELECT id FROM migration"), ["m1"]);
        // The shared database is as it was.
        let before = Connection::open(&shared).unwrap();
        assert_eq!(ids(&before, "SELECT id FROM session").len(), 3);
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
    fn an_agent_without_a_session_or_a_shared_database_starts_empty() {
        let dir = scratch("none");
        let agent = dir.join("agent");
        assert_eq!(
            seed(&dir.join("missing.db"), &agent, "ses_a").unwrap(),
            Seeded::Nothing
        );
        let shared = shared(&dir);
        assert_eq!(seed(&shared, &agent, "").unwrap(), Seeded::Nothing);
        assert!(!database(&agent).exists());
        assert!(home(&agent).is_dir());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_turn_and_the_reader_are_told_the_same_place() {
        let agent = Path::new("/data/agents/a1");
        let [(db_key, db), (home_key, dir)] = env(agent);
        assert_eq!((db_key.as_str(), db.as_str()), (DB_ENV, "/data/agents/a1/opencode/opencode.db"));
        assert_eq!((home_key.as_str(), dir.as_str()), (HOME_ENV, "/data/agents/a1/opencode"));
        assert_eq!(Path::new(&dir).join(FILE), Path::new(&db));
    }
}
