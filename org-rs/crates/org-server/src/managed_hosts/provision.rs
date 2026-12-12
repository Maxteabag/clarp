//! Reserve -> call -> publish. SQLite serializes just the decisions, including
//! across processes. A retry after a lost response repeats the same request.
use super::{assignment, hooks, retire, Assignments, HostLabel};
use crate::{members::Session, routing};
use axum::{extract::State, Json};
use org_core::{
    now_ms, random_token_hex, sha256_hex, ApiError, AppState, Principal, HOST_TOKEN_TTL_MS,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::time::Duration;

struct Job {
    user: String,
    host: String,
    token: String,
    developer: bool,
    lease: String,
}

enum Start {
    Assigned(Json<Value>),
    Wait,
    Retired(String),
    Call(Job),
}

fn member(session: &Session, conn: &Connection) -> Result<Principal, ApiError> {
    let who = Session::require_device(session.managed_principal(conn)?)?;
    if who.is_external_guest() {
        return Err(ApiError::forbidden(
            "forbidden",
            "external guests cannot provision a managed host",
        ));
    }
    Ok(who)
}

fn authority(session: &Session, who: &Principal, developer: bool) -> String {
    let snapshot = json!([
        session.fingerprint(),
        who.user_id,
        who.role,
        who.groups,
        who.admin_groups,
        who.email,
        developer
    ]);
    sha256_hex(snapshot.to_string().as_bytes())
}

fn stale() -> ApiError {
    ApiError::conflict(
        "provision_changed",
        "Host assignment or authorization changed",
    )
}

fn begin(state: &AppState, session: &Session, conn: &Connection) -> Result<Start, ApiError> {
    let who = member(session, conn)?;
    let assignments = Assignments::load(conn, &state.org_id)?;
    if let Some((host, kind)) = assignments.resolve(&who.user_id, &who.groups) {
        return assignment(conn, state, &who, host, kind).map(Start::Assigned);
    }
    if state.host_hooks.provision.is_none() {
        return Err(ApiError::not_found(
            "managed_host_not_assigned",
            "no managed host is assigned for this user, their groups, or organization default",
        ));
    }
    let hook_token = state
        .host_hooks
        .token
        .as_deref()
        .ok_or_else(hooks::failure)?;
    if hook_token.is_empty()
        || !hook_token.bytes().all(|b| b.is_ascii_graphic())
        || known_secret(conn, &sha256_hex(hook_token.as_bytes()))?
    {
        return Err(hooks::failure());
    }
    let now = now_ms();
    let developer = routing::developer(conn, &who)?;
    let auth = authority(session, &who, developer);
    let user = who.user_id;
    let lease = random_token_hex(16);
    // Lease is longer than the entire DNS + HTTP deadline. The lease ID
    // fences a late completion after a crash or scheduler pause.
    let until = now + 60_000;
    let existing = conn.query_row(
        "SELECT j.host_id,j.pending_secret,j.lease_until,j.authority=?3 AND
             t.revoked=0 AND t.expires_at>?4 AND t.user_id=?2 AND t.kind='host' AND t.host_id=j.host_id
         FROM host_jobs j LEFT JOIN tokens t ON t.token_hash=j.org_hash
         WHERE j.org_id=?1 AND j.user_id=?2 AND j.phase='pending'",
        params![state.org_id,user,auth,now],
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,
                 r.get::<_,Option<bool>>(3)?.unwrap_or(false))),
    ).optional()?;
    let (host, token) = if let Some((id, sealed, deadline, valid)) = existing {
        if deadline > now {
            return Ok(Start::Wait);
        }
        if !valid {
            conn.execute(
                "UPDATE host_jobs SET phase='stopping',pending_secret=NULL WHERE host_id=?1",
                [id],
            )?;
            return Ok(Start::Retired(user));
        }
        conn.execute(
            "UPDATE host_jobs SET lease=?2,lease_until=?3 WHERE host_id=?1",
            params![id, lease, until],
        )?;
        (id, state.signing_key.open_secret(&sealed)?)
    } else {
        let id = super::reservation::take(conn, &state.org_id, &user)?;
        let token = format!("pod_ht_{}", random_token_hex(24));
        let hash = sha256_hex(token.as_bytes());
        conn.execute(
            "INSERT INTO host_jobs(host_id,org_id,user_id,phase,developer,org_hash,authority,pending_secret,lease,lease_until)
             VALUES(?1,?2,?3,'pending',?4,?5,?6,?7,?8,?9)",
            params![id,state.org_id,user,developer,hash,auth,state.signing_key.seal_secret(&token)?,lease,until],
        )?;
        // Pending credentials are never accepted by authenticate_token.
        conn.execute(
            "INSERT INTO tokens(token_hash,kind,user_id,host_id,expires_at,created_at)
             VALUES(?1,'host',?2,?3,?4,?5)",
            params![hash, user, id, now + HOST_TOKEN_TTL_MS, now],
        )?;
        (id, token)
    };
    Ok(Start::Call(Job {
        user,
        host,
        token,
        developer,
        lease,
    }))
}

fn known_secret(conn: &Connection, hash: &str) -> Result<bool, ApiError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tokens WHERE token_hash=?1)
         OR EXISTS(SELECT 1 FROM host_jobs WHERE owner_hash=?1)
         OR EXISTS(SELECT 1 FROM org_meta WHERE key IN ('scim_token_hash','bootstrap_token_hash') AND value=?1)
         OR EXISTS(SELECT 1 FROM invites WHERE code_hash=?1)
         OR EXISTS(SELECT 1 FROM runners WHERE enrollment_token_hash=?1)",
        [hash], |r| r.get(0),
    )?)
}

fn recheck(
    state: &AppState,
    session: &Session,
    conn: &Connection,
    job: &Job,
) -> Result<Principal, ApiError> {
    let who = member(session, conn)?;
    let auth = authority(session, &who, routing::developer(conn, &who)?);
    let valid: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM host_jobs j JOIN tokens t ON t.token_hash=j.org_hash
         WHERE j.host_id=?1 AND j.org_id=?2 AND j.user_id=?3 AND j.lease=?4 AND j.phase='pending'
           AND j.authority=?5 AND j.org_hash=?6 AND j.lease_until>?7
           AND t.user_id=?3 AND t.host_id=?1 AND t.kind='host' AND t.revoked=0 AND t.expires_at>?7)",
        params![job.host,state.org_id,who.user_id,job.lease,auth,sha256_hex(job.token.as_bytes()),now_ms()],
        |r| r.get(0),
    )?;
    if !valid
        || Assignments::load(conn, &state.org_id)?
            .resolve(&who.user_id, &who.groups)
            .is_some()
    {
        return Err(stale());
    }
    Ok(who)
}

fn publish(
    state: &AppState,
    conn: &Connection,
    job: &Job,
    who: &Principal,
    created: hooks::Created,
) -> Result<Json<Value>, ApiError> {
    let owner_hash = sha256_hex(created.host_token.as_bytes());
    if known_secret(conn, &owner_hash)?
        || conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_hosts WHERE host_url=?1)",
            [&created.host_url],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(hooks::failure());
    }
    // Manual assignments predate the unique hash index.
    let mut manual = conn.prepare(
        "SELECT host_token_enc FROM managed_hosts m WHERE host_token_enc!=''
         AND NOT EXISTS(SELECT 1 FROM host_jobs WHERE host_id=m.id)",
    )?;
    for sealed in manual.query_map([], |r| r.get::<_, String>(0))? {
        if state.signing_key.open_secret(&sealed?)? == created.host_token {
            return Err(hooks::failure());
        }
    }
    let host = HostLabel {
        id: job.host.clone(),
        name: format!("ca-pod-host-{}", hooks::slug(&job.host)),
    };
    conn.execute(
        "INSERT INTO managed_hosts(id,org_id,user_id,host_name,host_url,host_token_enc,created_at_ms,updated_at_ms)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?7)",
        params![host.id,state.org_id,job.user,host.name,created.host_url,
            state.signing_key.seal_secret(&created.host_token)?,now_ms()],
    )?;
    conn.execute(
        "UPDATE host_jobs SET phase='ready',owner_hash=?2,pending_secret=NULL,lease=NULL,lease_until=0
         WHERE host_id=?1", params![host.id,owner_hash],
    )?;
    assignment(conn, state, who, &host, "user")
}

async fn complete(state: &AppState, session: &Session, job: Job) -> Result<Json<Value>, ApiError> {
    let created = tokio::time::timeout(
        Duration::from_secs(40),
        hooks::provision(state, &job.user, &job.host, &job.token, job.developer),
    )
    .await
    .unwrap_or_else(|_| Err(hooks::failure()));
    let outcome = state.db.write(|conn| {
        let who = match recheck(state, session, conn, &job) {
            Ok(p) => p,
            Err(error) => {
                // Do not retire another retry that took over an expired lease.
                conn.execute(
                    "UPDATE host_jobs SET phase='stopping',pending_secret=NULL
                     WHERE host_id=?1 AND lease=?2 AND phase!='ready'",
                    params![job.host, job.lease],
                )?;
                return Ok(Err(error));
            }
        };
        publish(state, conn, &job, &who, created?).map(Ok)
    });
    match outcome {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => {
            retire::flush(state, &job.user).await?;
            Err(error)
        }
        Err(error) => {
            // Publication rolled back or the hook failed. Preserve the
            // encrypted reservation for an idempotent retry.
            state.db.write(|conn| {
                conn.execute(
                    "UPDATE host_jobs SET lease_until=0 WHERE host_id=?1 AND lease=?2 AND phase='pending'",
                    params![job.host,job.lease],
                )?;
                Ok(())
            })?;
            Err(error)
        }
    }
}

pub(super) async fn provision_my_host(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Value>, ApiError> {
    loop {
        match state.db.write(|conn| begin(&state, &session, conn))? {
            Start::Assigned(response) => return Ok(response),
            Start::Call(job) => return complete(&state, &session, job).await,
            Start::Wait => tokio::time::sleep(Duration::from_millis(50)).await,
            Start::Retired(user) => {
                retire::flush(&state, &user).await?;
            }
        }
    }
}
