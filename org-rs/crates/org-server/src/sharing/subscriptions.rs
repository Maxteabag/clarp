use super::{belongs_to, check_scope, member, Input};
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use org_core::{
    auth::Session, bump_policy_revision_conn, current_policy_revision_conn, record_audit, ApiError,
    AppState,
};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) fn router() -> Router<AppState> {
    Router::new().route("/v1/skills/subscriptions", get(list).put(set))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscription {
    scope: String,
    enabled: bool,
}

async fn list(State(state): State<AppState>, session: Session) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        let p = member(session.human(&tx)?)?;
        let mut stmt =
            tx.prepare("SELECT scope FROM skill_subscriptions WHERE user_id=?1 ORDER BY scope")?;
        let scopes = stmt
            .query_map([&p.user_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Json(json!({"subscriptions": scopes})))
    })
}

async fn set(
    State(state): State<AppState>,
    session: Session,
    Input(input): Input<Subscription>,
) -> Result<Json<Value>, ApiError> {
    check_scope(&input.scope)?;
    state.db.write(|conn| {
        let p = member(session.human(conn)?)?;
        if !belongs_to(&p, &input.scope) {
            return Err(ApiError::forbidden(
                "forbidden_scope",
                "membership required",
            ));
        }
        let sql = if input.enabled {
            "INSERT INTO skill_subscriptions(user_id,scope) VALUES (?1,?2) ON CONFLICT DO NOTHING"
        } else {
            "DELETE FROM skill_subscriptions WHERE user_id=?1 AND scope=?2"
        };
        let changed = conn.execute(sql, params![p.user_id, input.scope])?;
        let revision = if changed > 0 {
            let rev = bump_policy_revision_conn(conn)?;
            record_audit(
                conn,
                Some(&p.user_id),
                "skill.subscription",
                &input.scope,
                "success",
                &json!({"enabled":input.enabled,"policy_revision":rev}),
            )?;
            rev
        } else {
            current_policy_revision_conn(conn)?
        };
        Ok(Json(
            json!({"scope":input.scope,"enabled":input.enabled,"policy_revision":revision}),
        ))
    })
}
