use crate::audit::record_audit;
use crate::auth::Principal;
use crate::error::ApiError;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS org_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL,
    active INTEGER NOT NULL DEFAULT 1,
    external_id TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS groups (
    id TEXT PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    data_classification TEXT NOT NULL DEFAULT 'internal',
    policy_json TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS group_members (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    is_group_admin INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (group_id, user_id)
);

CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    public_key TEXT,
    revoked INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tokens (
    token_hash TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    user_id TEXT REFERENCES users(id) ON DELETE CASCADE,
    device_id TEXT REFERENCES devices(id) ON DELETE CASCADE,
    host_id TEXT,
    revoked INTEGER NOT NULL DEFAULT 0,
    used INTEGER NOT NULL DEFAULT 0,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS invites (
    id TEXT PRIMARY KEY,
    code_hash TEXT NOT NULL UNIQUE,
    email TEXT NOT NULL,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL,
    groups_json TEXT NOT NULL DEFAULT '[]',
    room_ids_json TEXT NOT NULL DEFAULT '[]',
    expires_at INTEGER NOT NULL,
    used INTEGER NOT NULL DEFAULT 0,
    created_by TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS device_auth_sessions (
    device_code TEXT PRIMARY KEY,
    user_code TEXT NOT NULL UNIQUE,
    host_name TEXT NOT NULL,
    host_public_key TEXT,
    mode TEXT NOT NULL,
    status TEXT NOT NULL,
    approved_by_user_id TEXT,
    host_id TEXT,
    host_token TEXT,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS runners (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    groups_json TEXT NOT NULL DEFAULT '[]',
    enrollment_token_hash TEXT NOT NULL UNIQUE,
    enrolled INTEGER NOT NULL DEFAULT 0,
    host_public_key TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS oidc_states (
    state TEXT PRIMARY KEY,
    redirect_uri TEXT NOT NULL,
    code_challenge TEXT NOT NULL,
    code_challenge_method TEXT NOT NULL,
    device_name TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    used INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS skills (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    scope TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    policy TEXT NOT NULL DEFAULT 'approved',
    enabled INTEGER NOT NULL DEFAULT 1,
    tags_json TEXT NOT NULL DEFAULT '[]',
    content TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    created_by TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT 0,
    UNIQUE(name, version, scope)
);

CREATE TABLE IF NOT EXISTS mcp_servers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    transport TEXT NOT NULL,
    url TEXT,
    command TEXT,
    args_json TEXT NOT NULL DEFAULT '[]',
    scope TEXT NOT NULL,
    policy TEXT NOT NULL,
    auth_mode TEXT NOT NULL DEFAULT 'none',
    enabled INTEGER NOT NULL DEFAULT 1,
    allowed_tools_json TEXT NOT NULL DEFAULT '[]',
    requires_approval_tools_json TEXT NOT NULL DEFAULT '[]',
    upstream_headers_json TEXT NOT NULL DEFAULT '{}',
    created_by TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS managed_hosts (
    id TEXT PRIMARY KEY,
    org_id TEXT NOT NULL,
    user_id TEXT,
    group_slug TEXT,
    host_name TEXT NOT NULL,
    host_url TEXT NOT NULL,
    host_token_enc TEXT NOT NULL DEFAULT '',
    host_mode TEXT NOT NULL DEFAULT 'managed',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS routing_policies (
    scope TEXT PRIMARY KEY,
    policy_json TEXT NOT NULL,
    updated_by TEXT,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS mcp_approvals (
    id TEXT PRIMARY KEY,
    server_id TEXT NOT NULL REFERENCES mcp_servers(id) ON DELETE CASCADE,
    tool_name TEXT NOT NULL,
    arguments_json TEXT NOT NULL,
    requested_by_user_id TEXT NOT NULL,
    agent_id TEXT,
    status TEXT NOT NULL,
    resolved_by_user_id TEXT,
    resolved_at INTEGER,
    expires_at INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS artifacts (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    content_type TEXT NOT NULL,
    content TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    scope TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    source_room_id TEXT,
    source_agent TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS artifact_grants (
    artifact_id TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (artifact_id, user_id)
);

CREATE TABLE IF NOT EXISTS rooms (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    group_slug TEXT,
    max_hops INTEGER NOT NULL DEFAULT 2,
    stopped INTEGER NOT NULL DEFAULT 0,
    created_by TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS room_members (
    room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    is_guest INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (room_id, user_id)
);

CREATE TABLE IF NOT EXISTS room_messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    from_user_id TEXT NOT NULL,
    from_display_name TEXT NOT NULL,
    from_agent TEXT,
    trust_tier TEXT NOT NULL,
    body TEXT NOT NULL,
    mentions_json TEXT NOT NULL DEFAULT '[]',
    reply_to TEXT,
    hop_count INTEGER NOT NULL DEFAULT 0,
    artifacts_json TEXT NOT NULL DEFAULT '[]',
    ts_ms INTEGER NOT NULL,
    org_signature TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS shared_agents (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    group_slug TEXT NOT NULL,
    mode TEXT NOT NULL,
    summary TEXT NOT NULL,
    skills_json TEXT NOT NULL DEFAULT '[]',
    artifacts_json TEXT NOT NULL DEFAULT '[]',
    transcript_json TEXT NOT NULL DEFAULT '[]',
    redactions_count INTEGER NOT NULL DEFAULT 0,
    redacted_fields_json TEXT NOT NULL DEFAULT '[]',
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_turns (
    id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL REFERENCES shared_agents(id) ON DELETE CASCADE,
    from_user_id TEXT NOT NULL,
    from_display_name TEXT NOT NULL,
    body TEXT NOT NULL,
    attributed_prompt TEXT NOT NULL,
    ts_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    actor_user_id TEXT,
    action TEXT NOT NULL,
    resource TEXT NOT NULL,
    outcome TEXT NOT NULL,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    prev_hash TEXT NOT NULL,
    entry_hash TEXT NOT NULL
);
"#;

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, ApiError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )?;
        conn.execute_batch(SCHEMA_SQL)?;
        run_migrations(&conn);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open_in_memory() -> Result<Self, ApiError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )?;
        conn.execute_batch(SCHEMA_SQL)?;
        run_migrations(&conn);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn with_conn<F, T>(&self, f: F) -> Result<T, ApiError>
    where
        F: FnOnce(&Connection) -> Result<T, ApiError>,
    {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&guard)
    }

    /// A request can be suspended after authentication while reading its
    /// body or contacting an upstream. Check account lifetime again inside
    /// the same critical section as a write, so a departed user cannot
    /// recreate personal data after a successful deletion.
    pub fn with_active_account<F, T>(&self, actor: &Principal, f: F) -> Result<T, ApiError>
    where
        F: FnOnce(&Connection) -> Result<T, ApiError>,
    {
        self.with_conn(|conn| {
            if !actor.account_is_active(conn)? {
                return Err(ApiError::unauthorized(
                    "account_ended",
                    "Account is no longer active",
                ));
            }
            f(conn)
        })
    }

    pub fn audit(
        &self,
        actor_user_id: Option<&str>,
        action: &str,
        resource: &str,
        outcome: &str,
        metadata: Value,
    ) -> Result<i64, ApiError> {
        self.with_conn(|conn| {
            record_audit(conn, actor_user_id, action, resource, outcome, &metadata)
        })
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, ApiError> {
        self.with_conn(|conn| get_meta_conn(conn, key))
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), ApiError> {
        self.with_conn(|conn| set_meta_conn(conn, key, value))
    }
}

pub fn get_meta_conn(conn: &Connection, key: &str) -> Result<Option<String>, ApiError> {
    let val = conn
        .query_row(
            "SELECT value FROM org_meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(val)
}

pub fn set_meta_conn(conn: &Connection, key: &str, value: &str) -> Result<(), ApiError> {
    conn.execute(
        "INSERT INTO org_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn current_policy_revision_conn(conn: &Connection) -> Result<u64, ApiError> {
    let raw = get_meta_conn(conn, "policy_revision")?.unwrap_or_else(|| "1".to_string());
    Ok(raw.parse::<u64>().unwrap_or(1))
}

pub fn bump_policy_revision_conn(conn: &Connection) -> Result<u64, ApiError> {
    let next = current_policy_revision_conn(conn)? + 1;
    set_meta_conn(conn, "policy_revision", &next.to_string())?;
    Ok(next)
}

fn run_migrations(conn: &Connection) {
    let alters = [
        "ALTER TABLE mcp_approvals ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE skills ADD COLUMN description TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE skills ADD COLUMN policy TEXT NOT NULL DEFAULT 'approved'",
        "ALTER TABLE skills ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE skills ADD COLUMN tags_json TEXT NOT NULL DEFAULT '[]'",
        "ALTER TABLE skills ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE mcp_servers ADD COLUMN description TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE mcp_servers ADD COLUMN auth_mode TEXT NOT NULL DEFAULT 'none'",
        "ALTER TABLE mcp_servers ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE mcp_servers ADD COLUMN allowed_tools_json TEXT NOT NULL DEFAULT '[]'",
        "ALTER TABLE mcp_servers ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0",
    ];
    for sql in alters {
        let _ = conn.execute(sql, []);
    }
}
