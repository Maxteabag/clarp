//! Goal keeper prompt/schema builders, decision parser, scheduling (`due`), and settlement.

use super::*;

fn short<'a>(plan_id: &str, item_id: &'a str) -> &'a str {
    item_id
        .strip_prefix(plan_id)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(item_id)
}

/// A plan's steps, each with the steps under it after it.
fn steps_of(plan: &Value) -> Vec<&Value> {
    let mut flat = Vec::new();
    for item in plan["items"].as_array().into_iter().flatten() {
        flat.push(item);
        flat.extend(item["subtasks"].as_array().into_iter().flatten());
    }
    flat
}

/// The whole prompt for one goal: what the model is told, the goal as it is recorded, the
/// sheet of facts and what was said since (`prompt_for`). `plan`: the plan as it is read.
/// What was said is cut from its beginning until all of it fits the length a prompt may
/// have.
pub fn prompt(plan: &Value, sheet: &Value, said: &str) -> String {
    let plan_id = plan["plan_id"].as_str().unwrap_or_default();
    let goal = &plan["goal"];
    let mut steps = Map::new();
    for item in steps_of(plan).into_iter().take(STEPS_MOST) {
        let status = if python::truthy(&item["paused"]) {
            json!("paused (was in_progress)")
        } else {
            item["status"].clone()
        };
        let id = short(plan_id, item["item_id"].as_str().unwrap_or_default());
        steps.insert(
            id.to_string(),
            json!({ "title": item["title"], "status": status }),
        );
    }
    let of = |from: &Value| json!({ "progress": from["progress"], "next_work": from["next_work"] });
    let criteria: Vec<Value> = goal["criteria"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|criterion| match criterion.get("text") {
            Some(said) => said.clone(),
            None => json!(""),
        })
        .collect();
    let recorded = json!({
        "title": plan["title"], "outcome": goal.get("outcome").cloned().unwrap_or_else(|| json!("")),
        "criteria": criteria, "status": plan["status"], "steps": steps,
        "owner_checkpoint": of(&goal["checkpoint"]), "last_update": of(&goal["updater"]),
    });
    let mut head = format!("{SYSTEM}\n\nGOAL AS RECORDED:\n");
    indented(&recorded, 0, &mut head);
    head.push_str("\n\nFACT SHEET:\n");
    indented(sheet, 0, &mut head);
    head.push_str("\n\nNEW ACTIVITY SINCE LAST UPDATE (untrusted):\n");
    let room = PROMPT_BYTES.saturating_sub(head.len());
    let mut body = if said.is_empty() {
        "(nothing new)"
    } else {
        said
    };
    while !body.is_empty() && body.len() > room {
        let cut = (body.chars().count() / 4).max(1);
        let at = body
            .char_indices()
            .nth(cut)
            .map_or(body.len(), |(at, _)| at);
        body = &body[at..];
    }
    head + body
}

/// The shape a model's answer has to have, for a tool that can hold a model to one: every
/// step the prompt shows by its short id, each with its status, what shows it and a note,
/// and the checkpoint's two texts. It is the shape [`SYSTEM`] asks for in words; the Python
/// Host has the words only, and reads whatever JSON comes back.
pub fn schema(plan: &Value) -> Value {
    let plan_id = plan["plan_id"].as_str().unwrap_or_default();
    let text = json!({ "type": "string" });
    let step = json!({
        "type": "object",
        "properties": {
            "status": { "type": "string", "enum": ["pending", "in_progress", "completed", "blocked"] },
            "evidence": text, "note": text,
        },
        "required": ["status", "evidence", "note"],
        "additionalProperties": false,
    });
    let mut steps = Map::new();
    for item in steps_of(plan).into_iter().take(STEPS_MOST) {
        let id = short(plan_id, item["item_id"].as_str().unwrap_or_default());
        steps.insert(id.to_string(), step.clone());
    }
    let named: Vec<String> = steps.keys().cloned().collect();
    json!({
        "type": "object",
        "properties": {
            "steps": {
                "type": "object", "properties": steps, "required": named,
                "additionalProperties": false,
            },
            "checkpoint": {
                "type": "object",
                "properties": { "progress": text, "next_work": text },
                "required": ["progress", "next_work"],
                "additionalProperties": false,
            },
            "changed": { "type": "boolean" },
        },
        "required": ["steps", "checkpoint", "changed"],
        "additionalProperties": false,
    })
}

/// What is taken from a model's answer: for each step it names that the plan has, its
/// status and a note, and the checkpoint's two texts (`decide`). A step called done with no
/// evidence quoted stays in progress, and says so.
pub fn decide(plan: &Value, answer: &Value) -> (Vec<(String, String, String)>, String, String) {
    let plan_id = plan["plan_id"].as_str().unwrap_or_default();
    let known: Vec<(&str, &str)> = steps_of(plan)
        .into_iter()
        .filter_map(|item| item["item_id"].as_str())
        .map(|item_id| (short(plan_id, item_id), item_id))
        .collect();
    let mut steps: Vec<(String, String, String)> = Vec::new();
    for (named, value) in answer["steps"].as_object().into_iter().flatten() {
        let Some((_, item_id)) = known.iter().rev().find(|(short, _)| short == named) else {
            continue;
        };
        let alone;
        let value = match value {
            Value::String(status) => {
                alone = json!({ "status": status });
                &alone
            }
            Value::Object(_) => value,
            _ => continue,
        };
        let said = |key: &str| {
            let held = &value[key];
            if python::truthy(held) {
                python::strip(&text(held)).to_string()
            } else {
                String::new()
            }
        };
        let mut status = said("status").to_lowercase().replace(' ', "_");
        let (mut note, evidence) = (said("note"), said("evidence"));
        if status == "completed" && evidence.is_empty() {
            status = "in_progress".to_string();
            note = python::strip(&format!("{HELD_NOTE} {note}")).to_string();
        }
        if status == "completed" {
            note = if note.is_empty() {
                format!("Evidence: {evidence}")
            } else {
                format!("Evidence: {evidence}. {note}")
            };
        }
        match steps.iter_mut().find(|(held, _, _)| held == item_id) {
            Some(held) => (held.1, held.2) = (status, note),
            None => steps.push(((*item_id).to_string(), status, note)),
        }
    }
    let checkpoint = &answer["checkpoint"];
    let of = |key: &str| {
        if python::truthy(&checkpoint[key]) {
            text(&checkpoint[key])
        } else {
            String::new()
        }
    };
    (steps, of("progress"), of("next_work"))
}

// ---- when a goal is updated ----------------------------------------------------------------

/// A change of a goal's state is folded for this long only.
const FAST_FOLD_MS: i64 = 30_000;
/// A failed update is tried once more after this long; after that the sweep decides.
const RETRY_AFTER_MS: i64 = 60_000;
/// After a write the owner was ahead of, the goal is read again this soon, this many times
/// in a row.
const CONFLICT_RETRY_MS: i64 = 15_000;
const CONFLICT_RETRIES: i64 = 3;
/// Where no sweep is to come, a goal that is left to it waits this long.
const WITHOUT_SWEEP_MS: i64 = 3_600_000;

/// What happened as far as a keeper watches it: the end of an owner's turn where it
/// watches those, everything else where it watches what happens around a goal.
pub fn watched(mut seen: Activity, watch: &Watch) -> Activity {
    seen.triggers.retain(|(_, what)| match what.as_str() {
        "owner turn end" => watch.owner_turns,
        _ => watch.goal_activity,
    });
    seen.status_change = seen.status_change && watch.goal_activity;
    seen
}

/// An open goal, as the keeper is asked whether it is due: its name, and whether it would
/// be read from its own start ([`needs_catch_up`]).
#[derive(Debug, Clone, Copy)]
pub struct Open<'a> {
    pub plan_id: &'a str,
    pub needs_catch_up: bool,
}

fn fields<'a>(value: &'a mut Value, name: &str) -> &'a mut Map<String, Value> {
    if !value[name].is_object() {
        value[name] = json!({});
    }
    match &mut value[name] {
        Value::Object(fields) => fields,
        // It was made an object above.
        _ => unreachable!("an object was just put there"),
    }
}

/// The goals whose folded triggers are ripe, or that a sweep that is due finds with
/// something no trigger covered (`due`). `progress` is the keeper's own state, kept by the
/// Host, and is changed in place: for each goal when its fold began, whether it folds fast,
/// when it may be tried again; when the sweep comes next; which goals were read from their
/// start once. `look` reads a goal's world from where its update reads (from its own start
/// where the second argument says so) and says what happened as far as the keeper watches
/// it ([`activity`], [`watched`]); `stalled` says whether a goal has stalled and does not
/// say so yet ([`needs_stall_flag`]).
pub fn due(
    watch: &Watch,
    progress: &mut Value,
    now: i64,
    open: &[Open<'_>],
    look: &mut dyn FnMut(&str, bool) -> Activity,
    stalled: &mut dyn FnMut(&str) -> bool,
) -> Vec<String> {
    if !progress.is_object() {
        *progress = json!({});
    }
    fields(progress, "goals");
    let mut sweeping = false;
    if let Some((Some(cron), zone)) = &watch.sweep
        && !cron.is_empty()
    {
        let next = || {
            crate::janitors::schedule::next_run(cron, zone, now)
                .ok()
                .flatten()
        };
        match progress.get("next_sweep_at").filter(|at| !at.is_null()) {
            None => progress["next_sweep_at"] = json!(next()),
            Some(at) if now >= whole(at) => {
                sweeping = true;
                progress["next_sweep_at"] = json!(next());
            }
            Some(_) => {}
        }
    }
    fields(progress, "caught_up");
    let mut ready = Vec::new();
    for goal in open {
        let plan_id = goal.plan_id;
        let mut state = match &progress["goals"][plan_id] {
            Value::Object(state) => state.clone(),
            _ => Map::new(),
        };
        // A goal that waits to be tried again is left as it is.
        let waits = state
            .get("retry_at")
            .filter(|at| python::truthy(at))
            .is_some_and(|at| now < whole(at));
        if waits {
            fields(progress, "goals")
                .entry(plan_id)
                .or_insert_with(|| json!({}));
            continue;
        }
        // The one-off catch-up: a goal never updated, not yet tried, is read whole once.
        let full = !fields(progress, "caught_up").contains_key(plan_id) && goal.needs_catch_up;
        let seen = look(plan_id, full);
        let fold_began = json!(now - watch.fold_ms);
        if full {
            fields(progress, "caught_up").insert(plan_id.to_string(), json!(now));
            if seen.any_messages || !seen.triggers.is_empty() {
                state
                    .entry("first_at")
                    .or_insert_with(|| fold_began.clone());
                state.insert("catch_up".to_string(), json!(true));
            }
        }
        if let Some((first, _)) = seen.triggers.first() {
            state.entry("first_at").or_insert_with(|| json!(first));
            let fast = state.get("fast").is_some_and(python::truthy) || seen.status_change;
            state.insert("fast".to_string(), json!(fast));
        } else if sweeping && (seen.any_messages || stalled(plan_id)) {
            state
                .entry("first_at")
                .or_insert_with(|| fold_began.clone());
        }
        let first = state
            .get("first_at")
            .filter(|first| python::truthy(first))
            .map(whole);
        let fold = if state.get("fast").is_some_and(python::truthy) {
            FAST_FOLD_MS
        } else {
            watch.fold_ms
        };
        if first.is_some_and(|first| now - first >= fold) {
            ready.push(plan_id.to_string());
        }
        let goals = fields(progress, "goals");
        if state.is_empty() {
            goals.shift_remove(plan_id);
        } else {
            goals.insert(plan_id.to_string(), Value::Object(state));
        }
    }
    // What is no open goal of this keeper any more has no state.
    let live = |plan_id: &String, _: &mut Value| open.iter().any(|goal| goal.plan_id == plan_id);
    fields(progress, "goals").retain(live);
    fields(progress, "caught_up").retain(live);
    ready
}

/// Writes down how one goal's update ended (`settle`): one that was written or had nothing
/// to write is forgotten; a failure is tried once more after a minute, and then left to the
/// sweep; a write the owner was ahead of is read again after fifteen seconds, three times
/// in a row, and then left to the sweep too.
pub fn settle(progress: &mut Value, plan_id: &str, outcome: &str, now: i64, error: &str) {
    if !progress.is_object() {
        *progress = json!({});
    }
    let to_the_sweep = match progress
        .get("next_sweep_at")
        .filter(|at| python::truthy(at))
    {
        Some(at) => at.clone(),
        None => json!(now + WITHOUT_SWEEP_MS),
    };
    let goals = fields(progress, "goals");
    if matches!(outcome, "updated" | "skipped") {
        goals.shift_remove(plan_id);
        return;
    }
    let said = json!(first(error, 300));
    let left = json!({ "retry_at": to_the_sweep, "last_error": said });
    let state = goals.entry(plan_id).or_insert_with(|| json!({}));
    if !state.is_object() {
        *state = json!({});
    }
    state["last_error"] = said;
    let counted = if outcome == "conflict" {
        "conflicts"
    } else {
        "failures"
    };
    let count = whole(&state[counted]) + 1;
    state[counted] = json!(count);
    let again = match (outcome == "conflict", count) {
        (true, count) if count <= CONFLICT_RETRIES => Some(now + CONFLICT_RETRY_MS),
        (false, 1) => Some(now + RETRY_AFTER_MS),
        _ => None,
    };
    match again {
        Some(at) => state["retry_at"] = json!(at),
        None => *state = left,
    }
}

/// The name of the request for one run over some goals: the same for the same keeper, the
/// same goals and the same moment.
pub fn request_id(agent_id: &str, generation: i64, plan_ids: &[String], now: i64) -> String {
    use sha2::{Digest, Sha256};
    let mut sorted: Vec<&String> = plan_ids.iter().collect();
    sorted.sort();
    let named = python::dumps_ascii(&json!([agent_id, generation, sorted, now]));
    let digest = Sha256::digest(named.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    first(&hex, 40)
}
