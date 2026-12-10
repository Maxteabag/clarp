//! Schedule records and the pure book state machine (`Schedules`).

use serde::{Deserialize, Serialize};

use crate::{cron, text};

/// One persisted recurring schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub schedule_id: String,
    pub agent_id: String,
    /// The agent's session name when the schedule was created.
    pub session: String,
    pub name: String,
    pub cron_expression: String,
    pub prompt: String,
    pub enabled: bool,
    pub last_run_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Inputs for creating a new schedule.
#[derive(Debug, Clone, Copy)]
pub struct Made<'a> {
    /// Resolved `(agent_id, session)`, or `None` if no matching agent exists.
    pub agent: Option<(&'a str, &'a str)>,
    /// Raw session or agent identifier requested by the caller.
    pub named: &'a str,
    pub name: &'a str,
    pub cron: &'a str,
    pub prompt: &'a str,
    pub enabled: bool,
}

/// Partial update applied to an existing schedule.
#[derive(Debug, Clone, Copy, Default)]
pub struct Change<'a> {
    pub enabled: Option<bool>,
    pub name: Option<&'a str>,
    pub cron: Option<&'a str>,
    pub prompt: Option<&'a str>,
}

/// The schedules of a Host, ordered by creation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schedules {
    rows: Vec<Schedule>,
}

impl Schedules {
    /// Restores schedules from persisted rows.
    pub fn kept(rows: Vec<Schedule>) -> Self {
        Self { rows }
    }

    /// Returns all persisted rows.
    pub fn rows(&self) -> &[Schedule] {
        &self.rows
    }

    /// Looks up a single schedule by ID.
    pub fn get(&self, schedule_id: &str) -> Option<&Schedule> {
        self.rows
            .iter()
            .find(|schedule| schedule.schedule_id == schedule_id)
    }

    /// Returns true if at least one enabled schedule is due at or before `now_ms`.
    pub fn has_due(&self, now_ms: i64) -> bool {
        self.rows
            .iter()
            .any(|row| row.enabled && row.next_run_at.is_some_and(|at| at <= now_ms))
    }

    /// Creates a new schedule using the first 12 chars of `new_id` as the suffix.
    pub fn create(&mut self, made: &Made<'_>, new_id: &str, now_ms: i64) -> Result<&Schedule, String> {
        let Some((agent_id, session)) = made.agent else {
            return Err(format!(
                "Agent session {} not found",
                text::repr_text(made.named)
            ));
        };
        let parsed = cron::parse(made.cron)?;
        let id: String = new_id.chars().take(12).collect();
        self.rows.push(Schedule {
            schedule_id: format!("sched_{id}"),
            agent_id: agent_id.to_string(),
            session: session.to_string(),
            name: text::strip(made.name).to_string(),
            cron_expression: text::strip(made.cron).to_string(),
            prompt: text::strip(made.prompt).to_string(),
            enabled: made.enabled,
            last_run_at: None,
            next_run_at: made.enabled.then(|| parsed.next_run(now_ms)).flatten(),
            created_at: now_ms,
            updated_at: now_ms,
        });
        self.rows.last().ok_or_else(String::new)
    }

    /// Applies `change` to `schedule_id`. Returns `Ok(None)` when no matching schedule exists.
    pub fn update(
        &mut self,
        schedule_id: &str,
        change: &Change<'_>,
        now_ms: i64,
    ) -> Result<Option<&Schedule>, String> {
        let Some(place) = self
            .rows
            .iter()
            .position(|schedule| schedule.schedule_id == schedule_id)
        else {
            return Ok(None);
        };
        let was = &self.rows[place];
        let expression = change.cron.map(text::strip);
        let parsed = match expression {
            Some(expression) => Some(cron::parse(expression)?),
            None => None,
        };
        let enabled = change.enabled.unwrap_or(was.enabled);
        let next_run_at = if enabled && (!was.enabled || parsed.is_some()) {
            let read = match parsed {
                Some(parsed) => parsed,
                None => cron::parse(&was.cron_expression)?,
            };
            read.next_run(now_ms)
        } else if enabled {
            was.next_run_at
        } else {
            None
        };
        let schedule = &mut self.rows[place];
        if let Some(name) = change.name {
            schedule.name = text::strip(name).to_string();
        }
        if let Some(expression) = expression {
            schedule.cron_expression = expression.to_string();
        }
        if let Some(prompt) = change.prompt {
            schedule.prompt = text::strip(prompt).to_string();
        }
        schedule.enabled = enabled;
        schedule.next_run_at = next_run_at;
        schedule.updated_at = now_ms;
        Ok(Some(&self.rows[place]))
    }

    /// Deletes a schedule by ID, returning whether a matching entry existed.
    pub fn delete(&mut self, schedule_id: &str) -> bool {
        let before = self.rows.len();
        self.rows
            .retain(|schedule| schedule.schedule_id != schedule_id);
        self.rows.len() < before
    }

    /// Lists schedules filtered by `agent_id` (if non-empty) or `session` (if non-empty),
    /// or all schedules ordered by `(session, created_at)`.
    pub fn list(&self, session: &str, agent_id: &str) -> Vec<&Schedule> {
        let all = agent_id.is_empty() && session.is_empty();
        let mut listed: Vec<&Schedule> = self
            .rows
            .iter()
            .filter(|schedule| match (agent_id, session) {
                ("", "") => true,
                ("", session) => schedule.session == session,
                (agent_id, _) => schedule.agent_id == agent_id,
            })
            .collect();
        listed.sort_by_key(|schedule| schedule.created_at);
        if all {
            listed.sort_by(|a, b| a.session.cmp(&b.session));
        }
        listed
    }

    /// Returns all enabled schedules due at or before `now_ms`, oldest due time first.
    pub fn due(&self, now_ms: i64) -> Vec<&Schedule> {
        let mut due: Vec<&Schedule> = self
            .rows
            .iter()
            .filter(|schedule| {
                schedule.enabled && schedule.next_run_at.is_some_and(|next| next <= now_ms)
            })
            .collect();
        due.sort_by_key(|schedule| schedule.next_run_at);
        due
    }

    /// Advances every due schedule to its next run time and returns `(agent_id, session, prompt)`
    /// tuples in oldest-due-first order.
    pub fn run(&mut self, now_ms: i64) -> Vec<(String, String, String)> {
        let due: Vec<String> = self
            .due(now_ms)
            .into_iter()
            .map(|schedule| schedule.schedule_id.clone())
            .collect();
        let mut sent = Vec::new();
        for schedule_id in due {
            let Some(schedule) = self
                .rows
                .iter_mut()
                .find(|schedule| schedule.schedule_id == schedule_id)
            else {
                continue;
            };
            // Advance first so a failed send never causes a double fire.
            schedule.last_run_at = Some(now_ms);
            let parsed = cron::parse(&schedule.cron_expression).ok();
            schedule.next_run_at = parsed.and_then(|parsed| parsed.next_run(now_ms));
            schedule.updated_at = now_ms;
            sent.push((
                schedule.agent_id.clone(),
                schedule.session.clone(),
                schedule.prompt.clone(),
            ));
        }
        sent
    }
}
