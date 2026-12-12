use super::money::{micros, Amount};
use org_core::{record_audit, ApiError};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    user_id: Option<String>,
    group_slug: Option<String>,
    monthly_usd: Box<RawValue>,
    enforcement: String,
}

#[derive(Serialize)]
pub(super) struct Budget {
    user_id: Option<String>,
    group_slug: Option<String>,
    monthly_usd: Amount,
    enforcement: String,
    spent_usd: Amount,
    exceeded: bool,
}

#[derive(Serialize)]
pub(super) struct Budgets {
    budgets: Vec<Budget>,
}

#[derive(Serialize)]
pub(super) struct Updated {
    budget: Budget,
}

pub(super) fn month(conn: &Connection, now: i64) -> Result<String, ApiError> {
    Ok(conn
        .prepare_cached("SELECT strftime('%Y-%m', ?1 / 1000, 'unixepoch')")?
        .query_row([now], |row| row.get(0))?)
}

const VIEW: &str = "
    SELECT b.user_id, g.slug, b.monthly_usd_micros, b.enforcement,
           COALESCE(s.spent_usd_micros, 0)
    FROM usage_budgets b
    LEFT JOIN groups g ON g.id = b.group_id
    LEFT JOIN usage_monthly_spend s ON s.month = ?1
        AND s.kind = CASE WHEN b.user_id IS NULL THEN 'group' ELSE 'user' END
        AND s.target_id = COALESCE(b.user_id, b.group_id)";

fn read(row: &Row<'_>) -> rusqlite::Result<Budget> {
    let cap: i64 = row.get(2)?;
    let spent: i64 = row.get(4)?;
    Ok(Budget {
        user_id: row.get(0)?,
        group_slug: row.get(1)?,
        monthly_usd: Amount(cap.into()),
        enforcement: row.get(3)?,
        spent_usd: Amount(spent.into()),
        exceeded: spent >= cap,
    })
}

pub(super) fn list(conn: &Connection, now: i64) -> Result<Budgets, ApiError> {
    let mut stmt = conn.prepare(&format!("{VIEW} ORDER BY b.user_id, g.slug"))?;
    let budgets = stmt
        .query_map([month(conn, now)?], read)?
        .collect::<Result<_, _>>()?;
    Ok(Budgets { budgets })
}

pub(super) fn upsert(
    conn: &Connection,
    now: i64,
    actor: &str,
    request: Update,
) -> Result<Updated, ApiError> {
    let cap = micros(&request.monthly_usd)?;
    if !matches!(request.enforcement.as_str(), "soft" | "hard") {
        return Err(ApiError::bad_request(
            "invalid_enforcement",
            "expected soft or hard",
        ));
    }
    let (lookup, target) = match (&request.user_id, &request.group_slug) {
        (Some(id), None) => ("SELECT id FROM users WHERE id = ?1", id),
        (None, Some(slug)) => ("SELECT id FROM groups WHERE slug = ?1", slug),
        _ => {
            return Err(ApiError::bad_request(
                "invalid_target",
                "supply exactly one user_id or group_slug",
            ))
        }
    };
    let id: String = conn
        .query_row(lookup, [target], |r| r.get(0))
        .optional()?
        .ok_or_else(|| ApiError::not_found("unknown_target", "budget target not found"))?;
    let group_id = request.group_slug.as_ref().map(|_| &id);
    conn.execute(
        "INSERT INTO usage_budgets (user_id,group_id,monthly_usd_micros,enforcement)
         VALUES (?1,?2,?3,?4)
         ON CONFLICT DO UPDATE SET monthly_usd_micros=excluded.monthly_usd_micros,
                                   enforcement=excluded.enforcement",
        params![request.user_id, group_id, cap, request.enforcement],
    )?;
    record_audit(
        conn,
        Some(actor),
        "usage.budget.upsert",
        &id,
        "success",
        &json!({"user_id":request.user_id,"group_slug":request.group_slug,
                "monthly_usd_micros":cap,"enforcement":request.enforcement}),
    )?;
    let budget = conn.query_row(
        &format!("{VIEW} WHERE b.user_id = ?2 OR b.group_id = ?3"),
        params![month(conn, now)?, request.user_id, group_id],
        read,
    )?;
    Ok(Updated { budget })
}

pub(super) struct Account {
    kind: String,
    id: String,
    pub group_slug: Option<String>,
    spent: i64,
    cap: Option<i64>,
    hard: bool,
}

pub(super) fn accounts(
    conn: &Connection,
    user: &str,
    month: &str,
) -> Result<Vec<Account>, ApiError> {
    let mut stmt = conn.prepare_cached(
        "WITH targets(kind,id,slug) AS (
            SELECT 'user', ?1, NULL
            UNION ALL
            SELECT 'group', g.id, g.slug FROM group_members m
            JOIN groups g ON m.group_id = g.id WHERE m.user_id = ?1
         )
         SELECT t.kind, t.id, t.slug, COALESCE(s.spent_usd_micros,0),
                b.monthly_usd_micros, b.enforcement
         FROM targets t
         LEFT JOIN usage_monthly_spend s ON s.month = ?2 AND s.kind = t.kind AND s.target_id = t.id
         LEFT JOIN usage_budgets b ON (t.kind = 'user' AND b.user_id = t.id)
                                   OR (t.kind = 'group' AND b.group_id = t.id)",
    )?;
    let rows = stmt.query_map(params![user, month], |row| {
        Ok(Account {
            kind: row.get(0)?,
            id: row.get(1)?,
            group_slug: row.get(2)?,
            spent: row.get(3)?,
            cap: row.get(4)?,
            hard: row.get::<_, Option<String>>(5)?.as_deref() == Some("hard"),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

impl Account {
    pub fn exhausted(&self) -> bool {
        self.cap.is_some_and(|cap| self.spent >= cap)
    }

    pub fn hard_exhausted(&self) -> bool {
        self.hard && self.exhausted()
    }

    pub fn rejects(&self, cost: i64) -> bool {
        self.hard
            && self
                .cap
                .is_some_and(|cap| self.spent >= cap || cost > cap - self.spent)
    }

    pub fn charge(&mut self, conn: &Connection, month: &str, cost: i64) -> Result<(), ApiError> {
        self.spent = self
            .spent
            .checked_add(cost)
            .ok_or_else(|| ApiError::bad_request("usage_overflow", "monthly total out of range"))?;
        conn.execute(
            "INSERT INTO usage_monthly_spend(month,kind,target_id,spent_usd_micros)
             VALUES (?1,?2,?3,?4)
             ON CONFLICT(month,kind,target_id) DO UPDATE SET spent_usd_micros = excluded.spent_usd_micros",
            params![month,self.kind,self.id,self.spent],
        )?;
        Ok(())
    }
}
