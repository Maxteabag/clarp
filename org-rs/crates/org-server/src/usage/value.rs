use super::{money::Amount, signed_admin, transaction, Bearer};
use axum::{extract::State, Json};
use org_core::{authenticate_token, ApiError, AppState};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Feedback {
    event_id: String,
    minutes_saved: u16,
}

fn member(conn: &Connection, bearer: &Bearer) -> Result<String, ApiError> {
    let p = authenticate_token(conn, &bearer.0)?;
    if p.is_runner || p.is_external_guest() || p.host_id.is_some() {
        return Err(ApiError::forbidden(
            "member_required",
            "sign in as a member",
        ));
    }
    Ok(p.user_id)
}

pub(super) async fn recent(
    State(state): State<AppState>,
    bearer: Bearer,
) -> Result<Json<Value>, ApiError> {
    transaction(&state, TransactionBehavior::Deferred, |conn, _| {
        let user = member(conn, &bearer)?;
        let mut stmt=conn.prepare("SELECT event_id,service,ts_ms,minutes_saved FROM usage_ledger LEFT JOIN usage_feedback USING(event_id) WHERE user_id=?1 ORDER BY ts_ms DESC,event_id LIMIT 50")?;
        let rows=stmt.query_map([user],|r| Ok(json!({"event_id":r.get::<_,String>(0)?,"service":r.get::<_,String>(1)?,"ts_ms":r.get::<_,i64>(2)?,"minutes_saved":r.get::<_,Option<i64>>(3)?})))?.collect::<Result<Vec<_>,_>>()?;
        Ok(Json(json!({"events":rows})))
    })
}

pub(super) async fn submit(
    State(state): State<AppState>,
    bearer: Bearer,
    Json(f): Json<Feedback>,
) -> Result<Json<Value>, ApiError> {
    transaction(&state, TransactionBehavior::Immediate, |conn, now| {
        let user = member(conn, &bearer)?;
        if f.minutes_saved > 1440 {
            return Err(ApiError::bad_request(
                "invalid_minutes",
                "expected 0 through 1440",
            ));
        }
        let previous=conn.query_row("SELECT minutes_saved FROM usage_ledger LEFT JOIN usage_feedback USING(event_id) WHERE event_id=?1 AND user_id=?2",
            (&f.event_id,user),|r|r.get::<_,Option<u16>>(0)).optional()?.ok_or_else(||ApiError::not_found("unknown_event","usage event not found"))?;
        match previous {
            Some(n) if n != f.minutes_saved => {
                return Err(ApiError::conflict(
                    "feedback_exists",
                    "estimate already recorded",
                ))
            }
            None => {
                conn.execute("INSERT INTO usage_feedback(event_id,minutes_saved,submitted_ms) VALUES(?1,?2,?3)",(&f.event_id,f.minutes_saved,now))?;
            }
            _ => {}
        }
        Ok(Json(
            json!({"event_id":f.event_id,"minutes_saved":f.minutes_saved,"duplicate":previous.is_some()}),
        ))
    })
}

#[derive(Serialize)]
pub(super) struct Report {
    as_of_ms: i64,
    rows: Vec<Row>,
}
#[derive(Serialize)]
struct Row {
    service: String,
    events: i128,
    estimates: i128,
    cost_usd: Amount,
    cost_nok: Amount,
    minutes_saved: i128,
    hours_saved: f64,
}

pub(super) async fn roi(
    State(state): State<AppState>,
    bearer: Bearer,
) -> Result<Json<Report>, ApiError> {
    transaction(&state, TransactionBehavior::Deferred, |conn, now| {
        signed_admin(conn, &bearer)?;
        let mut stmt=conn.prepare("SELECT service,cost_usd_micros,cost_nok_micros,minutes_saved FROM usage_ledger LEFT JOIN usage_feedback USING(event_id) WHERE ts_ms<=?1")?;
        let mut rows = stmt.query([now])?;
        let mut totals = BTreeMap::new();
        while let Some(r) = rows.next()? {
            let sums = totals.entry(r.get::<_, String>(0)?).or_insert([0_i128; 5]);
            sums[0] += 1;
            sums[1] += i128::from(r.get::<_, i64>(1)?);
            sums[2] += i128::from(r.get::<_, i64>(2)?);
            if let Some(n) = r.get::<_, Option<i64>>(3)? {
                sums[3] += 1;
                sums[4] += i128::from(n);
            }
        }
        let rows = totals
            .into_iter()
            .map(
                |(service, [events, usd, nok, estimates, minutes_saved])| Row {
                    service,
                    events,
                    estimates,
                    cost_usd: Amount(usd),
                    cost_nok: Amount(nok),
                    minutes_saved,
                    hours_saved: minutes_saved as f64 / 60.0,
                },
            )
            .collect();
        Ok(Json(Report {
            as_of_ms: now,
            rows,
        }))
    })
}
