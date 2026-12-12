use super::{budgets, money::micros};
use org_core::{record_audit, ApiError, Role};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Submission {
    pub event_id: String,
    pub user_id: String,
    pub group_slug: Option<String>,
    pub service: String,
    pub input_units: i64,
    pub output_units: i64,
    pub cached_units: i64,
    pub cost_usd: Box<RawValue>,
    pub cost_nok: Box<RawValue>,
}

pub(crate) struct Event<'a> {
    pub event_id: &'a str,
    pub user_id: &'a str,
    pub group_slug: Option<&'a str>,
    pub service: &'a str,
    pub input_units: i64,
    pub output_units: i64,
    pub cached_units: i64,
    pub usd: i64,
    pub nok: i64,
}

impl Submission {
    pub fn event(&self) -> Result<Event<'_>, ApiError> {
        Ok(Event {
            event_id: &self.event_id,
            user_id: &self.user_id,
            group_slug: self.group_slug.as_deref(),
            service: &self.service,
            input_units: self.input_units,
            output_units: self.output_units,
            cached_units: self.cached_units,
            usd: micros(&self.cost_usd)?,
            nok: micros(&self.cost_nok)?,
        })
    }
}

#[derive(Serialize)]
pub(super) struct Receipt {
    pub duplicate: bool,
    pub exceeded: bool,
    pub hard_exhausted: bool,
}

pub(super) enum Outcome {
    Accepted(Receipt),
    Denied,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Source {
    Gateway,
    Host,
    Live,
    Http,
}

pub(super) fn permitted(conn: &Connection, user_id: &str) -> Result<(), ApiError> {
    let row: Option<(String, bool)> = conn
        .query_row(
            "SELECT role, active FROM users WHERE id = ?1",
            [user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((role, active)) = row else {
        return Err(ApiError::not_found("unknown_user", "usage user not found"));
    };
    if !active || matches!(Role::from_str_role(&role), None | Some(Role::ExternalGuest)) {
        return Err(ApiError::forbidden(
            "usage_forbidden",
            "active organization membership required",
        ));
    }
    Ok(())
}

impl Event<'_> {
    fn validate(&self) -> Result<(), ApiError> {
        if self.event_id.trim().is_empty()
            || self.event_id.trim() != self.event_id
            || self.event_id.len() > 256
            || self.event_id.chars().any(char::is_control)
        {
            return Err(ApiError::bad_request(
                "invalid_event_id",
                "invalid usage event identifier",
            ));
        }
        if !matches!(self.service, "llm" | "live_voice" | "tts" | "stt") {
            return Err(ApiError::bad_request(
                "invalid_service",
                "unknown usage service",
            ));
        }
        if [
            self.input_units,
            self.output_units,
            self.cached_units,
            self.usd,
            self.nok,
        ]
        .iter()
        .any(|n| *n < 0)
        {
            return Err(ApiError::bad_request(
                "invalid_usage",
                "negative units or cost",
            ));
        }
        Ok(())
    }

    fn duplicate(&self, conn: &Connection) -> Result<bool, ApiError> {
        let identical: Option<bool> = conn
            .query_row(
                "SELECT user_id = ?2 AND group_slug IS ?3 AND service = ?4
               AND input_units = ?5 AND output_units = ?6 AND cached_units = ?7
               AND cost_usd_micros = ?8 AND cost_nok_micros = ?9
             FROM usage_ledger WHERE event_id = ?1",
                params![
                    self.event_id,
                    self.user_id,
                    self.group_slug,
                    self.service,
                    self.input_units,
                    self.output_units,
                    self.cached_units,
                    self.usd,
                    self.nok
                ],
                |row| row.get(0),
            )
            .optional()?;
        match identical {
            None => Ok(false),
            Some(true) => Ok(true),
            Some(false) => Err(ApiError::conflict(
                "event_conflict",
                "event identifier already used",
            )),
        }
    }

    fn audit(
        &self,
        conn: &Connection,
        source: Source,
        outcome: &str,
        exceeded: bool,
        accounts: &[budgets::Account],
    ) -> Result<(), ApiError> {
        let groups: Vec<_> = accounts
            .iter()
            .filter_map(|a| a.group_slug.as_ref())
            .collect();
        let actor = (source != Source::Gateway).then_some(self.user_id);
        let source = match source {
            Source::Gateway => "gateway",
            Source::Host => "host",
            Source::Live => "live",
            Source::Http => "http_gateway",
        };
        record_audit(
            conn,
            actor,
            "usage.event",
            self.event_id,
            outcome,
            &json!({
                "source": source, "user_id": self.user_id, "group_slug": self.group_slug,
                "service": self.service, "cost_usd_micros": self.usd, "cost_nok_micros": self.nok,
                "exceeded": exceeded, "member_groups": groups,
            }),
        )?;
        Ok(())
    }

    /// The caller holds BEGIN IMMEDIATE through the ledger update and audit.
    pub(super) fn record(
        &self,
        conn: &Connection,
        source: Source,
        now: i64,
    ) -> Result<Outcome, ApiError> {
        self.validate()?;
        // In-flight provider charges are already incurred. A deactivation between
        // preflight and completion must close admission without losing the bill.
        let incurred = matches!(source, Source::Live | Source::Http);
        if !incurred {
            permitted(conn, self.user_id)?;
        } else if !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE id=?1)",
            [self.user_id],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(ApiError::not_found("unknown_user", "usage user not found"));
        }
        let duplicate = self.duplicate(conn)?;
        let month = budgets::month(conn, now)?;
        let mut accounts = budgets::accounts(conn, self.user_id, &month)?;
        if !duplicate {
            if let Some(slug) = self.group_slug {
                if !accounts
                    .iter()
                    .any(|a| a.group_slug.as_deref() == Some(slug))
                {
                    return Err(ApiError::bad_request(
                        "invalid_group",
                        "user must belong to the supplied group",
                    ));
                }
            }
            if !incurred
                && (accounts.iter().any(|a| a.rejects(self.usd))
                    || super::reservation::held(conn, self.user_id, now)?)
            {
                self.audit(conn, source, "denied", true, &accounts)?;
                return Ok(Outcome::Denied);
            }
            conn.execute(
                "INSERT INTO usage_ledger (event_id,user_id,group_slug,service,input_units,
                     output_units,cached_units,cost_usd_micros,cost_nok_micros,ts_ms)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    self.event_id,
                    self.user_id,
                    self.group_slug,
                    self.service,
                    self.input_units,
                    self.output_units,
                    self.cached_units,
                    self.usd,
                    self.nok,
                    now
                ],
            )?;
            for account in &mut accounts {
                account.charge(conn, &month, self.usd)?;
            }
        }
        let exceeded = accounts.iter().any(budgets::Account::exhausted);
        if !duplicate {
            self.audit(conn, source, "success", exceeded, &accounts)?;
        }
        Ok(Outcome::Accepted(Receipt {
            duplicate,
            exceeded,
            hard_exhausted: accounts.iter().any(budgets::Account::hard_exhausted),
        }))
    }
}
