//! Point-in-time administrative evidence. Region labels describe intent only.
use super::{budgets, signed_admin, transaction, Bearer};
use axum::{extract::State, Json};
use org_core::{sha256_hex, verify_audit_chain, ApiError, AppState};
use rusqlite::{Connection, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Serialize)]
pub(super) struct Snapshot {
    org_id: String,
    as_of_ms: i64,
    signing_key_id: String,
    users: Vec<Value>,
    routing: Vec<Value>,
    monthly_caps: budgets::Budgets,
    audit_chain: Value,
    zero_provider_key_exposure: Value,
}

// Match the current gateway credentials against member-visible configuration.
// Never include credential values, URLs, tool arguments or skill bodies in evidence.
fn exposure(conn: &Connection, keys: Option<&[String]>) -> Result<Value, ApiError> {
    let mut hits = 0;
    if let Some(keys) = keys {
        let mut stmt=conn.prepare("SELECT policy_json FROM routing_policies
            UNION ALL SELECT policy_json FROM groups
            UNION ALL SELECT name||description||content||tags_json FROM skills
            UNION ALL SELECT name||description||coalesce(url,'')||coalesce(command,'')||args_json||allowed_tools_json FROM mcp_servers")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let text: String = row.get(0)?;
            if keys.iter().any(|key| text.contains(key)) {
                hits += 1;
            }
        }
    }
    Ok(
        json!({"scope":"current Org HTTP and live bearer values in stored routing, group policies, skill text and MCP public configuration",
        "credentials_checked":keys.map(<[String]>::len),"matches":keys.map(|_|hits),
        "verified":keys.is_some_and(|k|!k.is_empty() && hits==0)}),
    )
}

pub(super) async fn snapshot(
    State(state): State<AppState>,
    bearer: Bearer,
) -> Result<Json<Snapshot>, ApiError> {
    transaction(&state, TransactionBehavior::Deferred, |conn, now| {
        signed_admin(conn, &bearer)?;
        let keys = crate::gateway::credentials()
            .zip(crate::live::credentials())
            .map(|(mut a, b)| {
                a.extend(b);
                a
            });
        let mut users = Vec::new();
        let mut stmt=conn.prepare("SELECT id,active,
            (SELECT max(ts_ms) FROM audit_log WHERE resource=u.id AND action='user_offboarded' AND outcome='success' AND json_valid(metadata_json) AND json_extract(metadata_json,'$.was_active')=1),
            (SELECT count(*) FROM tokens WHERE user_id=u.id AND revoked=0 AND expires_at>?1),
            (SELECT count(*) FROM devices WHERE user_id=u.id AND revoked=0),
            (SELECT count(*) FROM host_jobs WHERE user_id=u.id AND phase='stopping')
            FROM users u ORDER BY id")?;
        let mut rows = stmt.query([now])?;
        while let Some(r) = rows.next()? {
            users.push(json!({"user_id":r.get::<_,String>(0)?,"active":r.get::<_,bool>(1)?,
                "last_offboarded_ms":r.get::<_,Option<i64>>(2)?,"unrevoked_unexpired_tokens":r.get::<_,i64>(3)?,
                "unrevoked_devices":r.get::<_,i64>(4)?,"pending_host_stops":r.get::<_,i64>(5)?}));
        }
        let mut routing = Vec::new();
        let mut stmt =
            conn.prepare("SELECT scope,policy_json FROM routing_policies ORDER BY scope")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let p: Value = serde_json::from_str(&r.get::<_, String>(1)?)?;
            let tiers=p["profiles"].as_array().into_iter().flatten().map(|t|{
                let region=match t["id"].as_str(){Some("local")=>"local",Some("europe")=>"europe",Some("global")=>"global",_=>"unspecified"};
                let id=t["id"].as_str().filter(|id|keys.as_ref().is_some_and(|ks|!ks.iter().any(|k|id.contains(k))));
                json!({"id":id,"declared_region":region,"local_only":t["local_only"],"default":t["default"]})
            }).collect::<Vec<_>>();
            routing.push(json!({"scope":r.get::<_,String>(0)?,"managed_mode":p["managed_mode"],"allow_raw_models":p["allow_raw_models"],"tiers":tiers}));
        }
        let (ok, checked) = verify_audit_chain(conn)?;
        let head: Option<String> = conn.query_row(
            "SELECT (SELECT entry_hash FROM audit_log ORDER BY seq DESC LIMIT 1)",
            [],
            |r| r.get(0),
        )?;
        Ok(Json(Snapshot {
            org_id: state.org_id.clone(),
            as_of_ms: now,
            signing_key_id: format!(
                "sha256:{}",
                sha256_hex(state.signing_key.public_key_bytes())
            ),
            users,
            routing,
            monthly_caps: budgets::list(conn, now)?,
            audit_chain: json!({"ok":ok,"checked":checked,"head":head}),
            zero_provider_key_exposure: exposure(conn, keys.as_deref())?,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exposure_requires_credentials_and_reports_matches_without_values() {
        let state = AppState::new_in_memory("evidence").unwrap();
        state.db.with_conn(|conn| {
            assert_eq!(exposure(conn,None)?["verified"],false);
            assert_eq!(exposure(conn,Some(&[]))?["verified"],false);
            let keys = ["fixture-marker".to_owned()];
            assert_eq!(exposure(conn,Some(&keys))?["verified"],true);
            conn.execute("INSERT INTO routing_policies(scope,policy_json,updated_at_ms) VALUES ('org',?1,1)",
                         [r#"{"gateway_url":"https://example.invalid/?key=fixture-marker"}"#])?;
            let report=exposure(conn,Some(&keys))?;
            assert_eq!(report["verified"],false);
            assert_eq!(report["matches"],1);
            assert!(!report.to_string().contains("fixture-marker"));
            Ok(())
        }).unwrap();
    }
}
