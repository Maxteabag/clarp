use super::money::Amount;
use org_core::{ApiError, Principal};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Window {
    window: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Summary {
    rows: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    user_id: String,
    group_slug: Option<String>,
    service: String,
    input_units: i128,
    output_units: i128,
    cached_units: i128,
    cost_usd: Amount,
    cost_nok: Amount,
}

pub(super) fn read(
    conn: &Connection,
    now: i64,
    principal: &Principal,
    window: Window,
) -> Result<Summary, ApiError> {
    let days = window
        .window
        .as_deref()
        .unwrap_or("30d")
        .strip_suffix('d')
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u8>().ok())
        .filter(|n| (1..=30).contains(n))
        .ok_or_else(|| ApiError::bad_request("invalid_window", "expected 1d through 30d"))?;
    let start = now - i64::from(days) * 86_400_000;
    let mut sql = "SELECT user_id,group_slug,service,input_units,output_units,cached_units,
                     cost_usd_micros,cost_nok_micros FROM usage_ledger
                   WHERE ts_ms > ?1 AND ts_ms <= ?2"
        .to_owned();
    if !principal.is_org_admin() {
        sql.push_str(" AND user_id = ?3");
    }
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = if principal.is_org_admin() {
        stmt.query(params![start, now])?
    } else {
        stmt.query(params![start, now, principal.user_id])?
    };
    // SUM in SQLite overflows signed 64 bits. Accumulate in a wider integer
    // even for users who send large counters across multiple billing months.
    let mut totals = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key: (String, Option<String>, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
        let sums = totals.entry(key).or_insert([0_i128; 5]);
        for (index, sum) in sums.iter_mut().enumerate() {
            *sum += i128::from(row.get::<_, i64>(index + 3)?);
        }
    }
    let rows = totals
        .into_iter()
        .map(|((user_id, group_slug, service), totals)| Row {
            user_id,
            group_slug,
            service,
            input_units: totals[0],
            output_units: totals[1],
            cached_units: totals[2],
            cost_usd: Amount(totals[3]),
            cost_nok: Amount(totals[4]),
        })
        .collect();
    Ok(Summary { rows })
}
