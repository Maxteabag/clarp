//! Pure goal plan, step, criterion, checkpoint, and budget validation plus route request parsing.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Canonical plan/goal lifecycle statuses.
pub const PLAN_STATUSES: [&str; 6] = [
    "active",
    "paused",
    "blocked",
    "completed",
    "cancelled",
    "superseded",
];

/// Terminal plan statuses from which no further active progress occurs.
pub const TERMINAL_PLAN_STATUSES: [&str; 3] = ["completed", "cancelled", "superseded"];

/// Canonical step statuses within a plan.
pub const STEP_STATUSES: [&str; 5] = [
    "pending",
    "in_progress",
    "completed",
    "blocked",
    "skipped",
];

/// Canonical criterion verification statuses within a durable goal.
pub const CRITERION_STATUSES: [&str; 4] = ["pending", "met", "failed", "waived"];

/// Default ledger page limit when not supplied by a caller.
pub const DEFAULT_LEDGER_LIMIT: i128 = 200;

/// Maximum ledger page size accepted by `/goal-ledger`.
pub const MAX_LEDGER_LIMIT: i128 = 500;

/// Returns whether `status` is a recognized plan lifecycle status.
pub fn is_valid_plan_status(status: &str) -> bool {
    PLAN_STATUSES.contains(&status)
}

/// Returns whether `status` is a terminal plan status (`completed`, `cancelled`, `superseded`).
pub fn is_terminal_plan_status(status: &str) -> bool {
    TERMINAL_PLAN_STATUSES.contains(&status)
}

/// Returns whether `status` is a recognized step status.
pub fn is_valid_step_status(status: &str) -> bool {
    STEP_STATUSES.contains(&status)
}

/// Returns whether `status` is a recognized goal criterion status.
pub fn is_valid_criterion_status(status: &str) -> bool {
    CRITERION_STATUSES.contains(&status)
}

/// Checks whether transitioning a goal/plan from `from` to `to` is allowed.
pub fn can_transition_plan_status(from: &str, to: &str) -> bool {
    if !is_valid_plan_status(from) || !is_valid_plan_status(to) {
        return false;
    }
    if from == to {
        return true;
    }
    match from {
        "active" => matches!(to, "paused" | "blocked" | "completed" | "cancelled" | "superseded"),
        "paused" | "blocked" => matches!(to, "active" | "cancelled" | "superseded"),
        "completed" | "cancelled" | "superseded" => false,
        _ => false,
    }
}

/// Bounded execution budget for a durable goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GoalBudget {
    pub max_wakes: Option<u32>,
    pub max_duration_ms: Option<i64>,
    pub max_steps: Option<u32>,
}

/// Result of evaluating a goal's current usage against its [`GoalBudget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetStatus {
    WithinBudget,
    Exceeded(&'static str),
}

impl GoalBudget {
    /// Validates that any configured budget limits are strictly positive.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_wakes == Some(0) {
            return Err("max_wakes must be positive");
        }
        if self.max_duration_ms.is_some_and(|ms| ms <= 0) {
            return Err("max_duration_ms must be positive");
        }
        if self.max_steps == Some(0) {
            return Err("max_steps must be positive");
        }
        Ok(())
    }

    /// Evaluates whether the observed wakes, elapsed duration, and step count stay within budget.
    pub fn evaluate(&self, wakes_used: u32, elapsed_ms: i64, steps_count: u32) -> BudgetStatus {
        if self.max_wakes.is_some_and(|limit| wakes_used >= limit) {
            return BudgetStatus::Exceeded("wake budget exhausted");
        }
        if self
            .max_duration_ms
            .is_some_and(|limit| elapsed_ms >= limit)
        {
            return BudgetStatus::Exceeded("duration budget exhausted");
        }
        if self.max_steps.is_some_and(|limit| steps_count > limit) {
            return BudgetStatus::Exceeded("step budget exceeded");
        }
        BudgetStatus::WithinBudget
    }
}

/// Validates a checkpoint payload's required non-empty progress summary.
pub fn validate_checkpoint_payload(data: &Value) -> Result<String, &'static str> {
    let progress = data
        .get("progress")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if progress.is_empty() {
        return Err("checkpoint progress required");
    }
    Ok(progress.to_owned())
}

/// Validates a non-empty `session` query parameter for `/task-plan` and `/task-plans`.
pub fn validate_session_query(raw: Option<&str>) -> Result<&str, &'static str> {
    match raw.map(str::trim) {
        Some(session) if !session.is_empty() => Ok(session),
        _ => Err("session required"),
    }
}

/// Extracts a string field from a JSON object as `/task-plan/action` reads it:
/// strings pass through, `null`/`false`/missing become empty, other JSON values stringify.
pub fn extract_plan_field(data: &Map<String, Value>, key: &str) -> String {
    match data.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null | Value::Bool(false)) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Parsed `/task-plan/action` request payload.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanActionRequest {
    pub plan_id: String,
    pub revision: i64,
    pub action: String,
    pub data: Value,
}

/// Errors produced when parsing `/task-plan/action` JSON payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRequestError {
    BadRequest(&'static str),
    Conflict(&'static str),
}

/// Parses and validates a `/task-plan/action` JSON body.
pub fn parse_plan_action_request(body: &[u8]) -> Result<PlanActionRequest, PlanRequestError> {
    let given: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(body).unwrap_or(Value::Null)
    };
    let Some(given) = given.as_object() else {
        return Err(PlanRequestError::BadRequest("bad json"));
    };
    let plan_id = extract_plan_field(given, "plan_id");
    let Some(revision) = given.get("revision").and_then(Value::as_i64) else {
        return Err(PlanRequestError::Conflict("revision required"));
    };
    let action = extract_plan_field(given, "action");
    let data = given.get("data").cloned().unwrap_or(Value::Null);
    Ok(PlanActionRequest {
        plan_id,
        revision,
        action,
        data,
    })
}

/// Parses an optional document revision query parameter with Python-compatible error wording.
pub fn parse_document_revision(raw: Option<&str>) -> Result<Option<i64>, String> {
    match raw {
        None => Ok(None),
        Some(text) => text
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("invalid literal for int() with base 10: '{text}'")),
    }
}

/// Clamps a `/goal-ledger` page limit into `[1, 500]`.
pub fn clamp_ledger_limit(limit: i128) -> usize {
    limit.clamp(1, MAX_LEDGER_LIMIT) as usize
}

/// Validation errors for native goal route requests (`/agent-goal*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeGoalError {
    BadRequest(String),
    NotImplemented(String),
}

/// Validates backend and session preconditions for a native goal control action.
pub fn validate_native_goal_action(
    session: &str,
    objective: &str,
    is_start: bool,
    backend: &str,
    backend_label: &str,
    has_backend_session: bool,
) -> Result<(), NativeGoalError> {
    if session.is_empty() {
        return Err(NativeGoalError::BadRequest("session required".into()));
    }
    if is_start && objective.is_empty() {
        return Err(NativeGoalError::BadRequest("objective required".into()));
    }
    if backend != "codex" {
        return Err(NativeGoalError::NotImplemented(format!(
            "{backend_label} has no goal control Clarp can drive yet."
        )));
    }
    if !has_backend_session {
        return Err(NativeGoalError::BadRequest(
            "Send the agent a message first; a goal needs a conversation to run in.".into(),
        ));
    }
    Ok(())
}
