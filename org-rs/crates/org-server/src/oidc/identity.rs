//! The subject is scoped to its issuer. Neither a changed IdP configuration
//! nor a disable/re-enable cycle can make an older challenge valid again.
use super::OidcConfig;
use org_core::{get_meta_conn, ApiError};
use rusqlite::{params, Connection};

fn stale() -> ApiError {
    ApiError::unauthorized("stale_login", "start a new sign-in")
}

pub(super) fn current(conn: &Connection, config: &OidcConfig) -> Result<(), ApiError> {
    let raw = get_meta_conn(conn, "oidc_config")?.ok_or_else(stale)?;
    if &serde_json::from_str::<OidcConfig>(&raw)? != config {
        return Err(stale());
    }
    Ok(())
}

pub(super) fn bind(
    conn: &Connection,
    config: &OidcConfig,
    state: &str,
    user: &str,
) -> Result<(), ApiError> {
    current(conn, config)?;
    let valid: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM login_starts s JOIN oidc_states o USING(state)
         LEFT JOIN login_boundaries b ON b.user_id=?2
         LEFT JOIN login_issuers i ON i.user_id=?2
         WHERE s.state=?1 AND o.used=1 AND o.expires_at>?3
         AND s.generation>=coalesce(b.generation,0) AND (i.issuer IS NULL OR i.issuer=?4))",
        params![state, user, org_core::now_ms(), config.issuer_url],
        |r| r.get(0),
    )?;
    if !valid {
        return Err(stale());
    }
    conn.execute(
        "INSERT OR IGNORE INTO login_issuers(user_id,issuer) VALUES(?1,?2)",
        params![user, config.issuer_url],
    )?;
    conn.execute("DELETE FROM login_starts WHERE state=?1", [state])?;
    Ok(())
}
