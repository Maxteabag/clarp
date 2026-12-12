use crate::crypto::{now_ms, random_token_hex, sha256_hex};
use crate::error::ApiError;
use crate::models::Role;
use crate::{AppState, Db};
use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use rusqlite::{params, Connection, OptionalExtension};

pub const ACCESS_TOKEN_TTL_MS: i64 = 3_600_000; // 1 hour
pub const REFRESH_TOKEN_TTL_MS: i64 = 30 * 24 * 3_600_000; // 30 days
pub const HOST_TOKEN_TTL_MS: i64 = 365 * 24 * 3_600_000; // 1 year

#[derive(Debug, Clone)]
pub struct Principal {
    pub user_id: String,
    pub email: String,
    pub display_name: String,
    pub role: Role,
    pub device_id: Option<String>,
    pub host_id: Option<String>,
    pub is_runner: bool,
    pub groups: Vec<String>,
    pub admin_groups: Vec<String>,
}

impl Principal {
    pub fn is_human(&self) -> bool {
        !self.is_runner && self.host_id.is_none() && self.device_id.is_some()
    }

    pub fn is_org_owner(&self) -> bool {
        self.role == Role::OrgOwner
    }

    pub fn is_org_admin(&self) -> bool {
        matches!(self.role, Role::OrgOwner | Role::OrgAdmin)
    }

    pub fn is_external_guest(&self) -> bool {
        self.role == Role::ExternalGuest
    }

    pub fn is_member_of(&self, group_slug: &str) -> bool {
        self.groups.iter().any(|g| g == group_slug)
    }

    pub fn is_admin_of_group(&self, group_slug: &str) -> bool {
        if self.is_external_guest() {
            return false;
        }
        self.is_org_admin() || self.admin_groups.iter().any(|g| g == group_slug)
    }

    pub fn can_manage_scope(&self, scope: &str) -> bool {
        if self.is_external_guest() {
            return false;
        }
        if scope == "org" {
            return self.is_org_admin();
        }
        if let Some(slug) = scope.strip_prefix("group:") {
            return !slug.is_empty() && self.is_admin_of_group(slug);
        }
        false
    }

    pub fn can_read_scope(&self, scope: &str) -> bool {
        if self.is_external_guest() {
            return false;
        }
        if scope == "org" {
            return true;
        }
        if let Some(slug) = scope.strip_prefix("group:") {
            return !slug.is_empty() && (self.is_org_admin() || self.is_member_of(slug));
        }
        false
    }

    pub fn trust_tier(&self) -> &'static str {
        if self.is_external_guest() {
            "external_peer"
        } else {
            "internal"
        }
    }
}

pub fn extract_bearer_token(parts: &Parts) -> Result<String, ApiError> {
    bearer_from_headers(&parts.headers)
}

pub fn bearer_from_headers(headers: &axum::http::HeaderMap) -> Result<String, ApiError> {
    let header = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            ApiError::unauthorized("missing_authorization", "missing Authorization header")
        })?;
    let token = header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| ApiError::unauthorized("invalid_authorization", "expected Bearer token"))?;
    Ok(token.to_string())
}

pub fn load_user_groups(
    conn: &Connection,
    user_id: &str,
) -> Result<(Vec<String>, Vec<String>), ApiError> {
    let mut stmt = conn.prepare(
        "SELECT g.slug, gm.is_group_admin
         FROM group_members gm
         JOIN groups g ON g.id = gm.group_id
         WHERE gm.user_id = ?1
         ORDER BY g.slug ASC",
    )?;
    let mut rows = stmt.query(params![user_id])?;
    let mut groups = Vec::new();
    let mut admin_groups = Vec::new();
    while let Some(row) = rows.next()? {
        let slug: String = row.get(0)?;
        let is_admin: i64 = row.get(1)?;
        groups.push(slug.clone());
        if is_admin != 0 {
            admin_groups.push(slug);
        }
    }
    Ok((groups, admin_groups))
}

struct TokenRow {
    kind: String,
    user_id: Option<String>,
    device_id: Option<String>,
    host_id: Option<String>,
    revoked: i64,
    expires_at: i64,
}

// Enrolled Hosts can also exist independently of the managed directory.
// For a managed Host, check the current assignment as well as token revocation.
fn managed_scope(conn: &Connection, host: &str, user: &str, hash: &str) -> Result<bool, ApiError> {
    let (managed, eligible): (bool, bool) = conn.query_row(
        "SELECT m.id IS NOT NULL OR j.host_id IS NOT NULL,
                m.disabled=0 AND (m.user_id IS NULL OR m.user_id=?2)
                AND (m.group_slug IS NULL OR EXISTS(
                    SELECT 1 FROM group_members gm JOIN groups g ON g.id=gm.group_id
                    WHERE gm.user_id=?2 AND g.slug=m.group_slug))
                AND (j.host_id IS NULL OR (j.phase='ready' AND j.org_hash=?3
                     AND j.user_id=?2 AND j.org_id=m.org_id AND m.user_id=?2))
         FROM (SELECT ?1 AS id) h LEFT JOIN managed_hosts m ON m.id=h.id
         LEFT JOIN host_jobs j ON j.host_id=h.id",
        params![host, user, hash],
        |row| Ok((row.get(0)?, row.get::<_, Option<bool>>(1)?.unwrap_or(false))),
    )?;
    if managed && !eligible {
        return Err(ApiError::unauthorized(
            "host_inactive",
            "Host is not assigned",
        ));
    }
    Ok(managed)
}

pub fn authenticate_token(conn: &Connection, raw_token: &str) -> Result<Principal, ApiError> {
    let token_hash = sha256_hex(raw_token.as_bytes());
    let now = now_ms();
    let token_row: Option<TokenRow> = conn
        .query_row(
            "SELECT kind, user_id, device_id, host_id, revoked, expires_at
             FROM tokens WHERE token_hash = ?1",
            params![token_hash],
            |row| {
                Ok(TokenRow {
                    kind: row.get(0)?,
                    user_id: row.get(1)?,
                    device_id: row.get(2)?,
                    host_id: row.get(3)?,
                    revoked: row.get(4)?,
                    expires_at: row.get(5)?,
                })
            },
        )
        .optional()?;

    let Some(TokenRow {
        kind,
        user_id,
        device_id,
        host_id,
        revoked,
        expires_at,
    }) = token_row
    else {
        return Err(ApiError::unauthorized("invalid_token", "invalid token"));
    };

    if revoked != 0 || expires_at <= now {
        return Err(ApiError::unauthorized(
            "token_revoked_or_expired",
            "token is revoked or expired",
        ));
    }

    match kind.as_str() {
        "access" | "host" => {
            if kind == "access" {
                if let Some(ref dev_id) = device_id {
                    let dev_revoked: Option<i64> = conn
                        .query_row(
                            "SELECT revoked FROM devices WHERE id = ?1",
                            params![dev_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if dev_revoked != Some(0) {
                        return Err(ApiError::unauthorized(
                            "device_revoked",
                            "device is revoked",
                        ));
                    }
                }
            }
            let uid = user_id.ok_or_else(|| {
                ApiError::unauthorized("invalid_token", "token missing user binding")
            })?;
            let user_row: Option<(String, String, String, i64)> = conn
                .query_row(
                    "SELECT email, display_name, role, active FROM users WHERE id = ?1",
                    params![uid],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((email, display_name, role_str, active)) = user_row else {
                return Err(ApiError::unauthorized("user_not_found", "user not found"));
            };
            if active == 0 {
                return Err(ApiError::unauthorized("user_inactive", "user is inactive"));
            }
            let mut role = Role::from_str_role(&role_str)
                .ok_or_else(|| ApiError::unauthorized("invalid_role", "invalid user role"))?;
            let (groups, mut admin_groups) = load_user_groups(conn, &uid)?;
            if kind == "host" {
                let id = host_id.as_deref().ok_or_else(|| {
                    ApiError::unauthorized("invalid_token", "missing Host binding")
                })?;
                if managed_scope(conn, id, &uid, &token_hash)? {
                    if role == Role::ExternalGuest {
                        return Err(ApiError::unauthorized(
                            "host_inactive",
                            "Host is not assigned",
                        ));
                    }
                    // An owner's personal Host cannot administer the organization.
                    role = Role::Member;
                    admin_groups.clear();
                }
            }
            Ok(Principal {
                user_id: uid,
                email,
                display_name,
                role,
                device_id,
                host_id,
                is_runner: false,
                groups,
                admin_groups,
            })
        }
        "runner" => {
            let rid = host_id.ok_or_else(|| {
                ApiError::unauthorized("invalid_token", "runner token missing runner id")
            })?;
            let runner_row: Option<(String, String)> = conn
                .query_row(
                    "SELECT name, groups_json FROM runners WHERE id = ?1 AND enrolled = 1",
                    params![rid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((name, groups_json)) = runner_row else {
                return Err(ApiError::unauthorized(
                    "runner_not_found",
                    "runner not found or not enrolled",
                ));
            };
            let groups: Vec<String> = serde_json::from_str(&groups_json).unwrap_or_default();
            Ok(Principal {
                user_id: format!("runner:{rid}"),
                email: format!("{rid}@runner.local"),
                display_name: name,
                role: Role::Member,
                device_id: None,
                host_id: Some(rid),
                is_runner: true,
                groups,
                admin_groups: Vec::new(),
            })
        }
        _ => Err(ApiError::unauthorized(
            "invalid_token_kind",
            "token cannot be used for API authentication",
        )),
    }
}

impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let raw_token = extract_bearer_token(parts)?;
        state
            .db
            .with_conn(|conn| authenticate_token(conn, &raw_token))
    }
}

// Authenticate inside the transaction, after receiving the entire request.
// A principal captured before a slow body arrives can already be demoted,
// disabled or have had its device revoked when the write begins.
pub struct Session(String);

impl FromRequestParts<AppState> for Session {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, ApiError> {
        Ok(Self(extract_bearer_token(parts)?))
    }
}

impl Session {
    /// Recheck the credential after taking the writer and before any mutation.
    pub fn write<T>(
        &self,
        db: &Db,
        write: impl FnOnce(&Connection, Principal) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        db.write(|conn| write(conn, self.principal(conn)?))
    }

    /// Read authority and protected data from the same SQLite snapshot.
    pub fn read<T>(
        &self,
        db: &Db,
        read: impl FnOnce(&Connection, Principal) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        db.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let result = read(&tx, self.principal(&tx)?)?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn fingerprint(&self) -> String {
        sha256_hex(self.0.as_bytes())
    }

    pub fn principal(&self, conn: &Connection) -> Result<Principal, ApiError> {
        authenticate_token(conn, &self.0)
    }

    // These two Managed Host resources distinguish a suspended account from an
    // ordinary sign-in failure. Never turn a stale grant back into authority.
    pub fn managed_principal(&self, conn: &Connection) -> Result<Principal, ApiError> {
        match self.principal(conn) {
            Err(err) if err.status == axum::http::StatusCode::UNAUTHORIZED => {
                let suspended: bool = conn.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM tokens t JOIN users u ON u.id=t.user_id
                        WHERE t.token_hash=?1 AND t.kind IN ('access','host')
                          AND t.expires_at>?2 AND u.active=0)",
                    (self.fingerprint(), now_ms()),
                    |row| row.get(0),
                )?;
                if suspended {
                    return Err(ApiError::forbidden("user_inactive", "Account is inactive"));
                }
                Err(err)
            }
            other => other,
        }
    }

    pub fn human(&self, conn: &Connection) -> Result<Principal, ApiError> {
        Self::require_device(self.principal(conn)?)
    }

    pub fn require_device(p: Principal) -> Result<Principal, ApiError> {
        if !p.is_human() {
            return Err(ApiError::forbidden(
                "forbidden",
                "a signed-in user is required",
            ));
        }
        Ok(p)
    }

    pub fn admin(&self, conn: &Connection) -> Result<Principal, ApiError> {
        let p = self.human(conn)?;
        if !p.is_org_admin() {
            return Err(ApiError::forbidden(
                "forbidden",
                "organization administrator required",
            ));
        }
        Ok(p)
    }
}

pub fn issue_device_tokens(
    conn: &Connection,
    user_id: &str,
    device_id: &str,
) -> Result<(String, String), ApiError> {
    let now = now_ms();
    let access_token = format!("pod_at_{}", random_token_hex(24));
    let refresh_token = format!("pod_rt_{}", random_token_hex(32));
    let access_hash = sha256_hex(access_token.as_bytes());
    let refresh_hash = sha256_hex(refresh_token.as_bytes());

    conn.execute(
        "INSERT INTO tokens (token_hash, kind, user_id, device_id, host_id, revoked, used, expires_at, created_at)
         VALUES (?1, 'access', ?2, ?3, NULL, 0, 0, ?4, ?5)",
        params![access_hash, user_id, device_id, now + ACCESS_TOKEN_TTL_MS, now],
    )?;
    conn.execute(
        "INSERT INTO tokens (token_hash, kind, user_id, device_id, host_id, revoked, used, expires_at, created_at)
         VALUES (?1, 'refresh', ?2, ?3, NULL, 0, 0, ?4, ?5)",
        params![
            refresh_hash,
            user_id,
            device_id,
            now + REFRESH_TOKEN_TTL_MS,
            now
        ],
    )?;
    Ok((access_token, refresh_token))
}

pub fn create_test_user_and_token(
    state: &AppState,
    email: &str,
    display_name: &str,
    role: Role,
    groups: &[&str],
    admin_groups: &[&str],
) -> Result<(String, String), ApiError> {
    state.db.with_conn(|conn| {
        let now = now_ms();
        let user_id = format!("usr_{}", uuid::Uuid::new_v4().simple());
        conn.execute(
            "INSERT INTO users (id, email, display_name, role, active, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            params![user_id, email, display_name, role.as_str(), now],
        )?;

        for &slug in groups.iter().chain(admin_groups.iter()) {
            let group_id: String = match conn
                .query_row(
                    "SELECT id FROM groups WHERE slug = ?1",
                    params![slug],
                    |row| row.get(0),
                )
                .optional()?
            {
                Some(id) => id,
                None => {
                    let id = format!("grp_{}", uuid::Uuid::new_v4().simple());
                    conn.execute(
                        "INSERT INTO groups (id, slug, name, data_classification, policy_json, created_at)
                         VALUES (?1, ?2, ?3, 'internal', '{}', ?4)",
                        params![id, slug, slug, now],
                    )?;
                    id
                }
            };
            let is_admin = i64::from(admin_groups.contains(&slug));
            conn.execute(
                "INSERT INTO group_members (group_id, user_id, is_group_admin)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(group_id, user_id) DO UPDATE SET is_group_admin = MAX(is_group_admin, excluded.is_group_admin)",
                params![group_id, user_id, is_admin],
            )?;
        }

        let device_id = format!("dev_{}", uuid::Uuid::new_v4().simple());
        conn.execute(
            "INSERT INTO devices (id, user_id, name, revoked, created_at)
             VALUES (?1, ?2, 'test-device', 0, ?3)",
            params![device_id, user_id, now],
        )?;
        let (access_token, _) = issue_device_tokens(conn, &user_id, &device_id)?;
        Ok((user_id, access_token))
    })
}
