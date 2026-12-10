//! The desk of a machine's account seats, as an app with its owner's full rights is told it:
//! the answer of `GET /hotseat/desk`.
//!
//! The owner's own tool (Hotseat) is asked three things at once: its whole desk
//! (`tui --snapshot`), its list of accounts (`list --json`) and the work it knows of
//! (`bridge work`). What they answered is made into one desk ([`built`]): every account with
//! its windows, its state, its clocks of signing in, the work that stopped and the work
//! that was done. That desk is kept ([`Desk`]) and served as it was read ([`Desk::served`]):
//! serving reads nothing of the tool, and says of every number how old it is. A window
//! whose time to begin anew has passed since it was read is served without its number, and
//! an account that was used up by such a window is no longer said to be.
//!
//! Reading costs: the tool asks the providers. So a read is one at a time, not before a
//! minute after the last that worked and not before ten seconds after any attempt
//! ([`Desk::next_read_at`]), and only when an app asks for one. A read of which the first
//! asking failed makes no desk: the desk before it stays, and is said to be stale. A read of
//! which the list or the work failed makes a desk of what answered, and says which did not.
//!
//! The list is also what the strict answer of `GET /hotseat/status` is made of
//! ([`crate::seats::Seats`]): a read here hands it over, as a read of the switcher would.
//!
//! What the tool's list says of a Clarp Host's agents, and of a Host's work that stopped, it
//! has from the Host it is bridged to. A Host that is not that one says its own word of its
//! agents in that place ([`of_this_host`]).
//!
//! This is the Python Host's `hotseat_desk.py` and `hotseat_desk_reading.py` (wire schema
//! `clarp.hotseat-desk/1`), by that Host's own answers (`tools/desk-vectors.py`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::python;
use crate::seats::Seats;

pub const SCHEMA: &str = "clarp.hotseat-desk/1";
/// How old a desk, and a window of it, may be before it is said to be stale.
pub const STALE_MS: i64 = 10 * 60 * 1000;
/// The tool is not read again before this long after a read that worked: no more often
/// than the Python Host's own switcher may be set to read it.
pub const READ_EVERY_MS: i64 = 60 * 1000;
/// Nor before this long after any attempt, a failed one included: a read that failed can be
/// tried again soon, and an app in a loop still cannot hammer a tool that is down.
pub const RETRY_AFTER_MS: i64 = 10 * 1000;
/// What the tool is asked, and how many seconds each asking may take.
pub const DESK_ASKED: (&[&str], u64) = (&["tui", "--snapshot"], 45);
pub const LIST_ASKED: (&[&str], u64) = (&["list", "--json"], 45);
pub const WORK_ASKED: (&[&str], u64) = (&["bridge", "work"], 20);
/// How an asking of the tool failed. An app is told which of these it was (by the Python
/// Host's codes), and nothing else of a failure is kept: not what the tool printed, and not
/// what it said of why.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failed {
    /// It did not end within its time.
    #[serde(rename = "timeout")]
    TookTooLong,
    /// It could not be run, or it ended badly.
    #[serde(rename = "cli_failed")]
    DidNotRun,
    /// What it printed is no answer.
    #[serde(rename = "parse_failed")]
    NotReadable,
}
/// The windows that are an account's own: one of these at its limit and the account takes
/// no turn. A window of one model never is: the account still serves the other models.
const OF_THE_ACCOUNT: [&str; 3] = ["5h", "7d", "30d"];
const FAMILIES: [(&str, &str); 4] = [
    ("fable", "Fable"),
    ("opus", "Opus"),
    ("sonnet", "Sonnet"),
    ("haiku", "Haiku"),
];
/// No more of the work that was done is shown than this.
const WORK_SHOWN: usize = 40;
/// How long an agent whose last turn failed for a usage limit is listed as work that
/// stopped. One that nobody has touched for longer is at rest, and no work to continue.
pub const STOP_SHOWN_FOR_MS: i64 = 7 * 24 * 60 * 60 * 1000;

mod parse;
pub use parse::{resume_command, window_kind};
use parse::*;

// ---- an account ------------------------------------------------------------------------------

fn at_its_limit(windows: &[Value]) -> bool {
    windows.iter().any(|window| {
        let kind = window["kind"].as_str().unwrap_or("");
        OF_THE_ACCOUNT.contains(&kind) && number(&window["used_ratio"]).unwrap_or(0.0) >= 1.0
    })
}

/// The state of the account, and the code that goes with it (`_classify_account_state`).
/// `exhausted`: the account cannot take a turn: the tool says it is limited, or one of its
/// own windows is at its limit and no extra usage covers it.
fn state_of(
    error: &str,
    code: Option<&str>,
    limited: bool,
    windows: &[Value],
    extra_usage: bool,
) -> (&'static str, Option<String>) {
    let lower = error.to_lowercase();
    let login = ["expired", "revoked", "sign-in"]
        .iter()
        .any(|word| lower.contains(word));
    if code == Some("auth_error") || (lower.contains("token") && login) {
        return ("auth_error", Some("auth_error".to_string()));
    }
    if !error.is_empty() {
        let code = code.filter(|code| !code.is_empty());
        return ("error", Some(code.unwrap_or("provider_error").to_string()));
    }
    if limited || (!extra_usage && at_its_limit(windows)) {
        return ("exhausted", Some("exhausted".to_string()));
    }
    if windows.iter().any(|window| !window["used_ratio"].is_null()) {
        return ("ok", None);
    }
    ("unknown", None)
}

/// One account of the desk: `raw` as the tool's desk reports it, `row` what its list has for
/// the same tool and alias (`_account_row`).
fn account(raw: &Value, row: Option<&Value>, agents: &Value) -> Option<Value> {
    let tool = python::strip(&said(&[&raw["provider"]])).to_lowercase();
    let alias = python::strip(&said(&[&raw["alias"]])).to_string();
    if tool.is_empty() || alias.is_empty() {
        return None;
    }
    // When the tool checked this account, or nothing where it gave no time (a check that
    // failed, an account it never verified). Never the time of the read: that would date a
    // number nobody dated.
    let checked = ms_of_seconds(&raw["checked_at"]);
    let error = python::strip(&said(&[&raw["error"]])).to_string();
    let kept_reading = python::truthy(&raw["cached"]);
    let mut windows = Vec::new();
    for window in items(&raw["windows"]).iter().filter(|one| one.is_object()) {
        let label = python::strip(&said(&[&window["label"]])).to_string();
        let (kind, short) = window_kind(&tool, &label);
        let used = if error.is_empty() {
            ratio(&window["used"])
        } else {
            None
        };
        windows.push(json!({
            "kind": kind, "label": label, "short_label": short, "used_ratio": used,
            "remaining_ratio": left(used), "resets_at": ms_of_seconds(&window["reset"]),
            "observed_at": checked, "stale": kept_reading,
        }));
    }
    let mut adds = nothing_added();
    let nothing = json!({});
    let row = row.unwrap_or(&nothing);
    let added = match tool.as_str() {
        "claude" => claude_adds(row),
        "codex" => codex_adds(row),
        _ => Value::Null,
    };
    for (key, value) in added.as_object().into_iter().flatten() {
        adds.insert(key.clone(), value.clone());
    }
    let adds = Value::Object(adds);
    let limited = python::truthy(&raw["limited"]) || python::truthy(&adds["blocked"]);
    let (state, code) = state_of(
        &error,
        adds["error_code"].as_str(),
        limited,
        &windows,
        python::truthy(&adds["extra_usage"]),
    );
    let aliases: Vec<&Value> = match &raw["aliases"] {
        Value::Array(named) if !named.is_empty() => {
            named.iter().filter(|alias| alias.is_string()).collect()
        }
        _ => Vec::new(),
    };
    let aliases = if python::truthy(&raw["aliases"]) {
        json!(aliases)
    } else {
        json!([alias])
    };
    let notes: Vec<&Value> = items(&raw["profile_notes"])
        .iter()
        .filter(|note| {
            note.as_str()
                .is_some_and(|note| !python::strip(note).is_empty())
        })
        .collect();
    let credits = match &raw["reset_credits"] {
        Value::Number(credits) if !credits.is_f64() => raw["reset_credits"].clone(),
        _ => Value::Null,
    };
    let plan_code = said(&[&adds["plan_code"]]).to_lowercase();
    let plan_code = (!plan_code.is_empty()).then_some(plan_code);
    let sessions = |of: &str| count(&agents[of][alias.as_str()]);
    Some(json!({
        "provider": tool,
        "alias": alias,
        "display_alias": said(&[&raw["display_alias"], &json!(alias)]),
        "aliases": aliases,
        "email": said(&[&raw["email"], &adds["email"]]),
        "workspace": said(&[&raw["workspace"], &adds["workspace"]]),
        "plan": said(&[&raw["plan"], &adds["plan"]]),
        "plan_code": plan_code,
        "rate_limit_tier": said(&[&raw["rate_limit_tier"], &adds["rate_limit_tier"]]),
        "active": python::truthy(&raw["active"]),
        "saved": raw.get("saved").is_none_or(python::truthy),
        "can_switch": python::truthy(&raw["can_switch"]),
        "can_launch": python::truthy(&raw["can_launch"]),
        "limited": limited,
        "cached": kept_reading,
        "state": state,
        "error_code": code,
        "error": error,
        "warning": said(&[&raw["warning"]]),
        "profile_notes": notes,
        "no_reset_reason": python::strip(&said(&[&raw["no_reset_reason"]])),
        "checked_at": checked,
        "last_good_checked_at": if error.is_empty() { checked } else { None },
        "reset_credits": credits,
        "reset_credits_error": said(&[&raw["reset_credits_error"]]),
        "access_expires_at": adds["access_expires_at"],
        "access_hours_left": adds["access_hours_left"],
        "refresh_expires_at": adds["refresh_expires_at"],
        "signin_days_left": adds["signin_days_left"],
        "signin_due_soon": adds["signin_due_soon"],
        "token_expires_at": adds["token_expires_at"],
        "token_hours_left": adds["token_hours_left"],
        "api_key_present": adds["api_key_present"],
        "blocked_models": adds["blocked_models"],
        "extra_usage_enabled": adds["extra_usage_enabled"],
        "extra_usage_reason": adds["extra_usage_reason"],
        "live_sessions": sessions("live_by_account"),
        "would_use_sessions": sessions("would_use_by_account"),
        "windows": windows,
    }))
}

// ---- the agents and the work -----------------------------------------------------------------

/// What is said of the agents where the list says nothing of them (`_no_clarp_agents`).
pub fn no_agents() -> Value {
    json!({
        "total": 0, "live": 0, "claude_backed": 0,
        "by_backend": {}, "live_by_account": {}, "would_use_by_account": {},
    })
}

fn counts(named: &Value) -> Map<String, Value> {
    let named = named.as_object().into_iter().flatten();
    named
        .filter_map(|(name, said)| Some((name.clone(), json!(whole(said)?))))
        .collect()
}

/// One agent of this Host, as far as the desk says something of it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Agent<'a> {
    /// Its name in every request.
    pub session: &'a str,
    /// What a person calls it.
    pub name: &'a str,
    /// The tool it runs with, by the tool's name.
    pub tool: &'a str,
    /// The model it runs on; empty: the tool's own choice.
    pub model: &'a str,
    /// Where it works.
    pub cwd: &'a str,
    /// Whether a turn of it runs now.
    pub working: bool,
    /// Its tool's own session, once it has one.
    pub tool_session: Option<&'a str>,
    /// Why its work stopped and when, where it did and has not gone on since.
    pub stopped: Option<(Cause, i64)>,
    /// How many of its turns wait.
    pub waiting: usize,
}

/// Why an agent's work stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// Its last turn failed for a usage limit, and none has run since.
    UsageLimit,
    /// A turn of it waits for an account that serves it.
    WaitsForAnAccount,
    /// Its queue is held, with turns waiting in it.
    QueueHeld,
}

impl Cause {
    /// As the owner's tool names it.
    pub fn word(self) -> &'static str {
        match self {
            Self::UsageLimit => "usage_limit",
            Self::WaitsForAnAccount => "waiting_for_account",
            Self::QueueHeld => "queue_paused",
        }
    }
}

/// Whether work that stopped for this cause could go on, by what the reading says of the
/// account its tool is on: the shown alias of that account and its state, where one is in
/// use. A held queue is let go, not continued.
fn readiness(cause: Cause, tool: &str, in_use: Option<(&str, &str)>) -> Value {
    let (ready, hard, warning) = match (cause, in_use) {
        (Cause::QueueHeld, _) => {
            let held = "queue is paused; a prompt would only queue".to_string();
            (false, Some(held), None)
        }
        (_, None) => (false, Some(format!("no account of {tool} is in use")), None),
        (_, Some((alias, "ok"))) => (true, None, Some(format!("{alias} could serve it"))),
        (_, Some((alias, "unknown"))) => {
            let unknown = format!("what is left of {alias} is not known");
            (true, None, Some(unknown))
        }
        (_, Some((alias, "exhausted"))) => {
            (false, Some(format!("{alias} has no quota left")), None)
        }
        (_, Some((alias, "auth_error"))) => (false, Some(format!("{alias} is signed out")), None),
        (_, Some((alias, _))) => (false, Some(format!("{alias} could not be read")), None),
    };
    json!({ "ready": ready, "hard": hard, "warning": warning })
}

fn one_more(counts: &mut Map<String, Value>, of: &str) {
    let so_far = counts.get(of).and_then(Value::as_i64).unwrap_or(0);
    counts.insert(of.to_string(), json!(so_far + 1));
}

/// This Host's own word of its agents, in the place and in the shape of what the tool's
/// list says of a Clarp Host's (its `extensions.clarp`).
///
/// The tool has what it says there from the Host it is bridged to: on a machine with
/// another Host, that Host's agents and that Host's stopped work, which this Host could
/// neither vouch for nor continue. So the agents are this Host's, counted: each uses the
/// account its tool is on, which is the one the tool's desk says is in use. The work that
/// stopped is this Host's own first: each agent whose work stopped, with why and when, and
/// whether it could go on by what this reading says of the account its tool is on. Of the
/// work the tool says stopped, a Host's own is left to that Host; a session of the machine
/// that is no Host's stays, unless it is the session of one of this Host's agents: that is
/// no session to take up in a terminal. A stop for a usage limit is listed for a week
/// ([`STOP_SHOWN_FOR_MS`]); a turn that waits and a queue that is held are listed while
/// they do and are.
pub fn of_this_host(
    desk: &Value,
    list: Option<&Value>,
    agents: &[Agent<'_>],
    now_ms: i64,
) -> Value {
    let nothing = Value::Null;
    let listed_rows = list.unwrap_or(&nothing);
    // The account each tool is on, as the reading has it: its alias, the alias it is shown
    // by, and its state.
    let in_use = |tool: &str| {
        let rows = match tool {
            "claude" => by_alias(&listed_rows["accounts"]),
            "codex" => by_alias(&listed_rows["codex"]["accounts"]),
            _ => Map::new(),
        };
        items(&desk["accounts"]).iter().find_map(|raw| {
            let of = python::strip(&said(&[&raw["provider"]])).to_lowercase();
            let alias = python::strip(&said(&[&raw["alias"]])).to_string();
            if of != tool || !python::truthy(&raw["active"]) || alias.is_empty() {
                return None;
            }
            let read = account(raw, rows.get(&alias), &no_agents())?;
            let shown = said(&[&read["display_alias"]]);
            Some((alias, shown, said(&[&read["state"]])))
        })
    };
    let (mut by_tool, mut at_work) = (Map::new(), Map::new());
    let mut listed = Vec::new();
    let mut stopped: Vec<Value> = Vec::new();
    for agent in agents {
        one_more(&mut by_tool, agent.tool);
        let account = in_use(agent.tool);
        let alias = account.as_ref().map(|(alias, _, _)| alias.as_str());
        if let (true, Some(alias)) = (agent.working, alias) {
            one_more(&mut at_work, alias);
        }
        listed.push(json!({ "session": agent.session, "would_use": alias }));
        let long_ago = |at_ms: i64| now_ms - at_ms > STOP_SHOWN_FOR_MS;
        let its_stop = agent
            .stopped
            .filter(|(cause, at_ms)| *cause != Cause::UsageLimit || !long_ago(*at_ms));
        if let Some((cause, at_ms)) = its_stop {
            let of_account = account
                .as_ref()
                .map(|(_, shown, state)| (shown.as_str(), state.as_str()));
            stopped.push(json!({
                "kind": "clarp",
                "cause": cause.word(),
                "pending": agent.waiting,
                "id": agent.session,
                "name": agent.name,
                "backend": agent.tool,
                "model": agent.model,
                "account": alias,
                "cwd": agent.cwd,
                "stopped_at": at_ms as f64 / 1000.0,
                "readiness": readiness(cause, agent.tool, of_account),
            }));
        }
    }
    let said_stopped = list.map_or(&nothing, |list| &list["extensions"]["clarp"]["stopped"]);
    let of_an_agent = |item: &Value| {
        let id = said(&[&item["id"]]);
        let mut sessions = agents.iter().filter_map(|agent| agent.tool_session);
        sessions.any(|session| session == python::strip(&id))
    };
    let of_nobody = items(said_stopped)
        .iter()
        .filter(|item| item["kind"] == "native" && !of_an_agent(item));
    stopped.extend(of_nobody.cloned());
    let counted =
        |which: &dyn Fn(&Agent<'_>) -> bool| agents.iter().filter(|one| which(one)).count();
    json!({
        "agents": {
            "total": agents.len(),
            "live": counted(&|agent| agent.working),
            "claude_backed": counted(&|agent| agent.tool == "claude"),
            "by_backend": by_tool,
            "live_by_account": at_work,
            "agents": listed,
        },
        "stopped": stopped,
    })
}

/// The agents, counted, and the work that stopped, as the part of the list that is about a
/// Clarp Host says them (`_clarp_block`).
fn agents_and_stopped(of_the_host: Option<&Value>) -> (Value, Vec<Value>) {
    let nothing = Value::Null;
    let of_the_host = of_the_host.unwrap_or(&nothing);
    if !of_the_host.is_object() {
        return (no_agents(), Vec::new());
    }
    let mut agents = no_agents();
    let block = &of_the_host["agents"];
    if block.is_object() {
        let mut would_use = Map::new();
        for agent in items(&block["agents"]) {
            if let Some(account) = text_of(&agent["would_use"]) {
                let so_far = would_use.get(account).and_then(Value::as_i64).unwrap_or(0);
                would_use.insert(account.to_string(), json!(so_far + 1));
            }
        }
        agents = json!({
            "total": count(&block["total"]),
            "live": count(&block["live"]),
            "claude_backed": count(&block["claude_backed"]),
            "by_backend": counts(&block["by_backend"]),
            "live_by_account": counts(&block["live_by_account"]),
            "would_use_by_account": would_use,
        });
    }
    let stopped = items(&of_the_host["stopped"]).iter();
    (
        agents,
        stopped.filter(|one| one.is_object()).cloned().collect(),
    )
}

/// The work that stopped, as it is shown (`_stopped_rows`). What the tool did not say stays
/// unknown: a row of unknown kind cannot be continued, and an unknown cause is not shown as
/// a usage limit.
fn stopped_work(stopped: &[Value]) -> Vec<Value> {
    let mut shown = Vec::new();
    for item in stopped {
        let kind = item["kind"]
            .as_str()
            .filter(|kind| ["clarp", "native"].contains(kind));
        let cause = item["cause"].as_str().map_or("", python::strip);
        let id = python::strip(&said(&[&item["id"]])).to_string();
        if id.is_empty() {
            continue;
        }
        let tool = said(&[&item["backend"]]);
        let readiness = item["readiness"].as_object().map(|ready| {
            let word = |of: &str| ready.get(of).and_then(text_of);
            json!({
                "ready": ready.get("ready").is_some_and(python::truthy),
                "hard": word("hard"), "warning": word("warning"),
            })
        });
        let command = (kind == Some("native"))
            .then(|| resume_command(&tool, &id))
            .flatten();
        shown.push(json!({
            "kind": kind,
            "cause": (!cause.is_empty()).then_some(cause),
            "pending": count(&item["pending"]),
            "id": id,
            "name": said(&[&item["name"], &json!(id)]),
            "backend": tool,
            "model": said(&[&item["model"]]),
            "account": said(&[&item["account"]]),
            "cwd": said(&[&item["cwd"]]),
            "last_message": said(&[&item["last_message"]]),
            "stopped_at": ms_of_seconds(&item["stopped_at"]),
            "readiness": readiness,
            "resume_command": command,
        }));
    }
    shown
}

fn recent_work(work: Option<&Value>) -> Vec<Value> {
    let nothing = Value::Null;
    let listed = items(work.map_or(&nothing, |work| &work["items"])).iter();
    let mut shown = Vec::new();
    for item in listed.take(WORK_SHOWN).filter(|one| one.is_object()) {
        let id = python::strip(&said(&[&item["id"]])).to_string();
        if id.is_empty() {
            continue;
        }
        let tool = said(&[&item["provider"]]);
        let can_resume = python::truthy(&item["can_resume"]);
        let live = python::truthy(&item["live"]);
        let command = (can_resume && !live)
            .then(|| resume_command(&tool, &id))
            .flatten();
        let state = said(&[&item["state"], &json!("unknown")]);
        shown.push(json!({
            "id": id,
            "provider": tool,
            "title": said(&[&item["title"]]),
            "state": state,
            "updated_at": ms_of_seconds(&item["updated"]),
            "cwd": said(&[&item["cwd"]]),
            "live": live,
            "can_resume": can_resume,
            "can_reboot": python::truthy(&item["can_reboot"]),
            "reason": said(&[&item["reason"]]),
            "resume_command": command,
        }));
    }
    shown
}

/// The desk, made of what the tool answered to its three askings (`_build_desk_snapshot`):
/// its whole desk, and its list and its work where those answered. `of_the_host`: what is
/// said of a Clarp Host's agents and stopped work.
fn built(
    desk: &Value,
    list: Option<&Value>,
    of_the_host: Option<&Value>,
    work: Option<&Value>,
    observed_at: i64,
) -> Value {
    let nothing = Value::Null;
    let listed = list.unwrap_or(&nothing);
    let rows = [
        ("claude", by_alias(&listed["accounts"])),
        ("codex", by_alias(&listed["codex"]["accounts"])),
    ];
    let (agents, stopped) = agents_and_stopped(of_the_host);
    let mut accounts = Vec::new();
    for raw in items(&desk["accounts"])
        .iter()
        .filter(|one| one.is_object())
    {
        let tool = python::strip(&said(&[&raw["provider"]])).to_lowercase();
        let alias = python::strip(&said(&[&raw["alias"]])).to_string();
        let of_tool = rows.iter().find(|(named, _)| *named == tool);
        let row = of_tool.and_then(|(_, rows)| rows.get(&alias));
        accounts.extend(account(raw, row, &agents));
    }
    let errors: Vec<&Value> = items(&desk["errors"])
        .iter()
        .filter(|error| {
            error
                .as_str()
                .is_some_and(|error| !python::strip(error).is_empty())
        })
        .collect();
    let sessions = match &desk["sessions"] {
        Value::Number(sessions) if !sessions.is_f64() => desk["sessions"].clone(),
        _ => json!(0),
    };
    json!({
        "v": 1,
        "observed_at": observed_at,
        "sessions": sessions,
        "errors": errors,
        "clarp_agents": agents,
        "accounts": accounts,
        "stopped_work": stopped_work(&stopped),
        "recent_work": recent_work(work),
    })
}

mod state;
pub use state::*;
