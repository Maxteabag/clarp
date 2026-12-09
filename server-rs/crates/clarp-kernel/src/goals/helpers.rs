//! Pure validation, text normalization, history, and item construction helpers for goals.

use super::*;

pub(super) fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// What Python takes for true: nothing empty, no zero, no null.
pub(super) fn is_true(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

pub(super) fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(is_true)
}

/// A value as the text it is, where what is not true is no text.
pub(super) fn plain(value: Option<&Value>) -> String {
    match value {
        Some(value) if is_true(value) => text(value),
        _ => String::new(),
    }
}

pub(super) fn stripped(value: Option<&Value>) -> String {
    plain(value).trim().to_string()
}

pub(super) fn clip(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

pub(super) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A name of at most 60 characters: a longer one keeps its beginning and gets a mark of the
/// whole.
pub(super) fn bounded_key(key: &str) -> String {
    if key.chars().count() > 60 {
        format!("{}-{}", clip(key, 48), &sha256_hex(key)[..10])
    } else {
        key.to_string()
    }
}

/// The id of a step: the plan's, and the name the step was given.
pub fn item_key(
    plan_id: &str,
    stable_id: &str,
    token_hex: &mut dyn FnMut(usize) -> String,
) -> String {
    let clean = match stable_id.trim() {
        "" => format!("item-{}", token_hex(6)),
        clean => clean.to_string(),
    };
    format!("{plan_id}:{}", bounded_key(&clean))
}

pub(super) fn starting_status(raw: &Map<String, Value>) -> Result<&str, Refused> {
    let status = match raw.get("status") {
        None | Some(Value::Null) => "pending",
        Some(Value::String(status)) if ITEM_STATUSES.contains(&status.as_str()) => status,
        Some(_) => return refuse("invalid task status"),
    };
    if matches!(status, "skipped" | "deferred" | "removed")
        && stripped(raw.get("detail")).is_empty()
    {
        return refuse("omitted work requires a reason");
    }
    Ok(status)
}

pub(super) fn new_item(
    plan_id: &str,
    item_id: String,
    parent_id: Option<String>,
    position: usize,
    raw: &Map<String, Value>,
    status: &str,
    now: i64,
) -> Result<Item, Refused> {
    let title = stripped(raw.get("title"));
    if title.is_empty() {
        return refuse("task title required");
    }
    let required = match raw.get("required") {
        None => 1,
        Some(Value::Bool(flag)) => i64::from(*flag),
        Some(Value::Number(number)) => number.as_i64().unwrap_or(1),
        Some(Value::String(given)) => given
            .trim()
            .parse()
            .map_err(|_| Refused(format!("invalid literal for int() with base 10: '{given}'")))?,
        Some(_) => return refuse("required must be a number or a boolean"),
    };
    Ok(Item {
        required,
        item_id,
        plan_id: plan_id.to_string(),
        parent_id,
        position: position as i64,
        title: clip(&title, 500),
        detail: clip(&plain(raw.get("detail")), 2_000),
        status: status.to_string(),
        created_at: now,
        started_at: (status == "in_progress").then_some(now),
        completed_at: TERMINAL_ITEM_STATUSES.contains(&status).then_some(now),
        active_ms: 0,
    })
}

pub(super) fn set(state: &mut Map<String, Value>, fields: Value) {
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            state.insert(key, value);
        }
    }
}

pub(super) fn generation(state: &Map<String, Value>) -> i64 {
    state.get("generation").and_then(Value::as_i64).unwrap_or(0)
}

pub(super) fn check_revision(
    plan: &Plan,
    revision: Option<i64>,
    next_command: impl FnOnce() -> String,
) -> Result<(), Refused> {
    match revision {
        None if plan.goal.is_some() => Err(Refused(format!(
            "revision required for durable goal {} (now revision {}): run `clarp-goal {}`",
            plan.plan_id,
            plan.revision,
            next_command()
        ))),
        Some(revision) if revision != plan.revision => {
            refuse("plan changed; reload before editing")
        }
        _ => Ok(()),
    }
}

/// A checkpoint's texts as its history entry keeps them: a text longer than
/// [`HISTORY_EXCERPT`] characters becomes its first characters and `…`, beside its whole size
/// in UTF-8 bytes (`<name>_bytes`) and the hex SHA-256 of its UTF-8 bytes (`<name>_sha256`), both
/// of the text without the blanks around it as the checkpoint keeps it, by which a client tells
/// whether it is the text the goal's checkpoint holds. Shorter texts and
/// other entries stay as they are.
pub fn excerpted(detail: &mut Value) {
    let Some(fields) = detail.as_object_mut() else {
        return;
    };
    for name in ["progress", "next_work"] {
        let Some(Value::String(said)) = fields.get(name) else {
            continue;
        };
        // An excerpt already: its size and digest are the whole text's, kept as they are.
        if fields.contains_key(&format!("{name}_sha256")) {
            continue;
        }
        // Measured as the checkpoint keeps it: without the blanks around it.
        let text = said.trim();
        if text.chars().count() <= HISTORY_EXCERPT {
            continue;
        }
        let (bytes, digest) = (text.len(), sha256_hex(text));
        let mut excerpt: String = text.chars().take(HISTORY_EXCERPT).collect();
        excerpt.push('…');
        fields.insert(name.to_string(), json!(excerpt));
        fields.insert(format!("{name}_bytes"), json!(bytes));
        fields.insert(format!("{name}_sha256"), json!(digest));
    }
}

/// Adds an entry to the goal's history, and counts it in the plan's ledger.
pub(super) fn remember(plan: &mut Plan, goal: &mut Goal, kind: &str, revision: i64, detail: Value, now: i64) {
    plan.event_count += 1;
    plan.last_event_at = Some(now);
    goal.history
        .push(json!({ "at": now, "kind": kind, "revision": revision, "detail": detail }));
    goal.bound();
}

/// A plan's own record of something that happened to it: a step, an end.
pub(super) fn note(plan: &mut Plan, kind: &str, detail: Value, now: i64) {
    let revision = plan.revision + 1;
    let Some(mut goal) = plan.goal.take() else {
        plan.history
            .push(json!({ "at": now, "kind": kind, "revision": revision, "detail": detail }));
        return;
    };
    if matches!(kind, "completed" | "cancelled" | "blocked") {
        let reason = match plain(detail.get("reason")) {
            given if !given.is_empty() => given,
            _ if kind == "completed" => "Completion criteria have recorded evidence".to_string(),
            _ => format!("Goal {kind}"),
        };
        let next = generation(&goal.continuation) + 1;
        set(
            &mut goal.continuation,
            json!({
                "state": kind, "reason": reason, "due_at": null, "request_id": "",
                "lease_until": null, "generation": next, "observed_state": kind,
                "observed_reason": reason, "observed_at": now,
            }),
        );
    }
    remember(plan, &mut goal, kind, revision, detail, now);
    plan.goal = Some(goal);
}

/// Stops the clock of the steps that run: a paused goal's work is not running.
pub(super) fn freeze_running(plan: &mut Plan, now: i64) {
    for item in &mut plan.items {
        if item.status == "in_progress"
            && let Some(started) = item.started_at.take()
        {
            item.active_ms += (now - started).max(0);
        }
    }
}

pub(super) fn thaw_running(plan: &mut Plan, now: i64) {
    for item in &mut plan.items {
        if item.status == "in_progress" && item.started_at.is_none() {
            item.started_at = Some(now);
        }
    }
}

/// Ends the steps that run, as a plan that ends this way ends them.
pub(super) fn close_running(plan: &mut Plan, plan_status: &str, now: i64) {
    let terminal = match plan_status {
        "cancelled" => "pending",
        "blocked" => "blocked",
        _ => "completed",
    };
    for item in &mut plan.items {
        if item.status != "in_progress" {
            continue;
        }
        if let Some(started) = item.started_at.take() {
            item.active_ms += (now - started).max(0);
        }
        item.status = terminal.to_string();
        item.completed_at = TERMINAL_ITEM_STATUSES.contains(&terminal).then_some(now);
    }
}

pub(super) fn step_name<'a>(plan_id: &str, item_id: &'a str) -> &'a str {
    item_id
        .strip_prefix(plan_id)
        .and_then(|suffix| suffix.strip_prefix(':'))
        .unwrap_or(item_id)
}

pub(super) fn step_names(plan_id: &str, mut items: Vec<&Item>) -> String {
    items.sort_by_key(|item| item.position);
    items
        .iter()
        .map(|item| step_name(plan_id, &item.item_id))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn require_completion(plan: &Plan) -> Result<(), Refused> {
    let Plan {
        plan_id, revision, ..
    } = plan;
    let unresolved = |item: &Item| {
        item.required != 0 && !matches!(item.status.as_str(), "completed" | "removed")
    };
    let required: Vec<_> = plan.items.iter().filter(|item| unresolved(item)).collect();
    if !required.is_empty() {
        let items = step_names(plan_id, required);
        return Err(Refused(format!(
            "required work remains unresolved: {items}; settle each with `clarp-goal step \
             {plan_id} {revision} ITEM completed` (or removed, with a reason)"
        )));
    }
    let running: Vec<_> = plan
        .items
        .iter()
        .filter(|item| item.status == "in_progress")
        .collect();
    if !running.is_empty() {
        let items = step_names(plan_id, running);
        return Err(Refused(format!(
            "running work must be resolved or deferred before completion: {items}; \
             `clarp-goal step {plan_id} {revision} ITEM completed` (or deferred, with a reason)"
        )));
    }
    match &plan.goal {
        Some(goal) => {
            let criteria = goal.fields.get("criteria").and_then(Value::as_array);
            let missing: Vec<_> = criteria
                .into_iter()
                .flatten()
                .filter(|criterion| {
                    stripped(criterion.get("evidence")).is_empty()
                        && !truthy(criterion.get("waived"))
                })
                .map(|criterion| plain(criterion.get("id")))
                .collect();
            if !missing.is_empty() {
                let names = missing.join(", ");
                let example = missing
                    .iter()
                    .map(|id| format!("\"{id}\":\"...\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(Refused(format!(
                    "completion requires evidence for every acceptance criterion \
                     (or the owner's waiver of it, with a reason); missing: {names}. Record it with \
                     `clarp-goal checkpoint {plan_id} {revision} \
                     '{{\"progress\":\"...\",\"next_work\":\"...\",\"evidence\":{{{example}}}}}'`, \
                     then `clarp-goal complete {plan_id} REVISION` with the revision it answers"
                )));
            }
        }
        None => {
            if plan.items.iter().any(|item| item.status != "completed") {
                return refuse("unfinished legacy work cannot be completed");
            }
        }
    }
    Ok(())
}

/// A new goal from what it was given, and whether its owner is to be woken for it.
pub(super) fn new_goal(
    agent_id: &str,
    title: &str,
    raw: &Value,
    native: &str,
    now: i64,
) -> Result<(Goal, bool), Refused> {
    let outcome = match plain(raw.get("outcome")) {
        given if !given.is_empty() => given.trim().to_string(),
        _ => title.trim().to_string(),
    };
    let criteria = raw.get("criteria").and_then(Value::as_array);
    let Some(criteria) = criteria.filter(|list| !list.is_empty() && list.len() <= 100) else {
        return refuse("goal requires 1–100 completion criteria");
    };
    let limits = raw.get("limits").and_then(Value::as_str);
    let Some(limits) = limits.filter(|limits| !limits.trim().is_empty()) else {
        return refuse(
            "explicit goal limits required (use \"No additional limits\" if applicable)",
        );
    };
    let texts: Vec<String> = criteria
        .iter()
        .map(|criterion| text(criterion).trim().to_string())
        .collect();
    if texts.iter().any(String::is_empty) {
        return refuse("completion criteria must not be empty");
    }
    let enroll = match raw.get("enroll") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return refuse("enroll must be a boolean"),
    };
    if enroll && native.is_empty() {
        return refuse("recovery enrollment requires a bound native conversation");
    }
    let limit = match raw.get("recovery_limit") {
        None => 5,
        Some(given) => given.as_i64().unwrap_or(5),
    };
    let criteria: Vec<Value> = texts
        .iter()
        .enumerate()
        .map(|(n, text)| json!({ "id": format!("criterion-{}", n + 1), "text": text, "evidence": "" }))
        .collect();
    let mut goal = Goal::default();
    set(
        &mut goal.fields,
        json!({
            "outcome": outcome,
            "limits": limits,
            "owner_agent_id": agent_id,
            "native_session_id": native,
            "criteria": criteria,
            "checkpoint": null,
            "recovery_limit": limit.clamp(1, 20),
        }),
    );
    set(
        &mut goal.continuation,
        json!({
            "generation": 0,
            "state": if enroll { "ready" } else { "not_enrolled" },
            "reason": if enroll { "Awaiting owner checkpoint" } else { "Recovery not enrolled" },
            "due_at": if enroll { json!(now + 120_000) } else { Value::Null },
            "attempts": 0,
            "lease_until": null,
            "request_id": "",
        }),
    );
    goal.history.push(
        json!({ "at": now, "kind": "created", "revision": 0, "detail": { "outcome": outcome } }),
    );
    Ok((goal, enroll))
}
