//! The "agents working" chip: what a phone shows of the fleet on its lock screen.
//!
//! A phone that shows the fleet's work as a Live Activity leaves the Host a token for it,
//! and the Host keeps the activity current by pushes: how many agents work, how many need
//! the owner, the agent whose turn started last, and up to five rows. This is the Python
//! Host's contract (`docs/live-items.md` §8, `server/lib/live_activity.py`) as rules
//! without a store, a clock or a push service:
//!
//! - what the chip says of a fleet ([`content`]): top-level agents only; a helper's work
//!   and its wait belong to the agent it works under;
//! - when it is said ([`Pacer`]): Apple budgets these pushes, so routine change (a tool
//!   after a tool) goes out at most every fifteen seconds; a turn that starts or ends, or
//!   another lead, at once but ten seconds after the last push at the earliest; and a
//!   rising count of what needs the owner at once and loud;
//! - which activities a phone left ([`Register`]).
//!
//! Held to the Python Host's own module by `tests/fixtures/chip-vectors.json`.

mod budget;

pub use budget::{Activity, BURST, Budget, DAY_MOST, Day, Left, REFILL_S, Register, Spent};

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{python, tools};

/// How many rows the chip has.
pub const MOST_ROWS: usize = 5;
/// The least time between two pushes of routine change, and of a change of the chip's shape.
pub const EVERY_MS: i64 = 15_000;
pub const SHAPE_FLOOR_MS: i64 = 10_000;
/// How long a phone may show a state before it says that it is old.
pub const STALE_AFTER_S: i64 = 15 * 60;

const WORKING: [&str; 5] = ["thinking", "responding", "tool", "compacting", "limited"];
const WAITING: &str = "waiting";

/// The name an agent is shown by: a person's name, not the name of a session.
/// `clarp-memory-expert` and `CLARP-MEMORY-EXPERT` read `Clarp Memory Expert`; `Team Rachel`
/// stays as it is.
pub fn shown_name(persona: &str) -> String {
    let separated = persona.contains(['-', '_']);
    let shouted = persona.chars().count() > 3
        && persona == persona.to_uppercase()
        && persona != persona.to_lowercase()
        && !persona.contains(' ');
    if !(separated || shouted) {
        return persona.to_string();
    }
    let spaced = persona.replace(['-', '_'], " ");
    let words = spaced.split(' ').filter(|word| !word.is_empty());
    let named: Vec<String> = words
        .map(|word| {
            let mut signs = word.chars();
            let first = signs.next().map(|sign| sign.to_uppercase().to_string());
            first.unwrap_or_default() + &signs.as_str().to_lowercase()
        })
        .collect();
    named.join(" ")
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(yes) => *yes,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(list) => !list.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// A text field as Python makes a text of it (`str(value or "")`).
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other if truthy(other) => python::dumps(other),
        _ => String::new(),
    }
}

/// The tool an activity says is running, when it says so as a record.
fn tool_of(activity: &Value) -> Option<&Value> {
    Some(&activity["tool"]).filter(|tool| tool.is_object())
}

fn tool_headline(tool: &Value) -> String {
    let name = text(&tool["name"]);
    let supplied = text(&tool["label"]);
    let mut label = python::strip(&supplied);
    let category = match &tool["category"] {
        category if truthy(category) => text(category),
        _ => tools::describe(&name, &json!({})).category.to_string(),
    };
    let placeholder = label.eq_ignore_ascii_case("null") || label.eq_ignore_ascii_case("none");
    let of_a_path = matches!(category.as_str(), "read" | "edit" | "write" | "list");
    if of_a_path && label.contains('/') {
        let whole = label.trim_end_matches('/');
        label = whole.rsplit('/').next().unwrap_or(whole);
    }
    let verb = match category.as_str() {
        "exec" => "Running",
        "read" => "Reading",
        "list" => "Listing",
        "search" => "Searching",
        "edit" => "Editing",
        "write" => "Writing",
        "fetch" => "Fetching",
        "todo" => "Planning",
        "agent" => "Delegating",
        _ => "Calling",
    };
    // A path tool with no target can still say what it is doing.
    if placeholder || (of_a_path && label.is_empty()) {
        return verb.to_string();
    }
    let what = if label.is_empty() { &name } else { label };
    if what.is_empty() {
        return "Using a tool".to_string();
    }
    python::strip(&format!("{verb} {what}")).to_string()
}

/// What an agent is doing, in the words the apps use. Never empty.
pub fn headline(activity: &Value) -> String {
    if activity["veiled"] == true {
        let head = text(&activity["headline"]);
        return if head.is_empty() {
            crate::hidden_coordination::working_headline(None)
        } else {
            head
        };
    }
    let state = match &activity["state"] {
        state if truthy(state) => text(state),
        _ => "idle".to_string(),
    };
    if state == "tool" {
        return tool_of(activity).map_or_else(|| "Using a tool".to_string(), tool_headline);
    }
    let said = text(&activity["headline"]);
    if !said.is_empty() {
        return said;
    }
    let word = match state.as_str() {
        "thinking" => "Thinking",
        "responding" => "Responding",
        "compacting" => "Compacting",
        "waiting" => "Waiting for you",
        "limited" => "Waiting for the usage limit",
        "interrupted" => "Interrupted",
        "background" => "Background work",
        "idle" => "Idle",
        _ => "Working",
    };
    word.to_string()
}

/// An agent as the chip may show it: who it is, under whom it works, and what its turn
/// shows now, when the stream of turns told.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shown {
    pub session: String,
    pub persona: String,
    /// The agent it is a helper of, by id or by session; empty for an agent of its own.
    pub helper_of: String,
    pub archived: bool,
    /// One that only tidies up: its work is not "agents working".
    pub janitor: bool,
    /// What its turn shows: the record every `status` of the stream replaces whole.
    pub activity: Value,
}

impl Shown {
    fn listed(&self) -> bool {
        !self.archived && !self.janitor
    }
}

/// One row of the chip.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub agent_id: String,
    pub session: String,
    pub persona: String,
    pub state: String,
    pub headline: String,
    pub tool: Option<String>,
    pub started_at_ms: Option<i64>,
    pub turn_started_ms: Value,
}

impl Row {
    /// A row for an agent with what its turn shows.
    pub fn of(agent_id: &str, agent: &Shown) -> Self {
        let activity = &agent.activity;
        let tool = tool_of(activity);
        let started = [
            tool.map_or(&Value::Null, |tool| &tool["started_at_ms"]),
            &activity["since_ms"],
            &activity["turn_started_ms"],
        ];
        let started = started.into_iter().find(|moment| truthy(moment));
        let name = if agent.persona.is_empty() {
            &agent.session
        } else {
            &agent.persona
        };
        Self {
            agent_id: agent_id.to_string(),
            session: agent.session.clone(),
            persona: shown_name(name),
            state: match &activity["state"] {
                state if truthy(state) => text(state),
                _ => "idle".to_string(),
            },
            headline: headline(activity),
            tool: tool.and_then(|tool| match &tool["name"] {
                Value::Null => None,
                name => Some(text(name)),
            }),
            started_at_ms: started.and_then(whole),
            turn_started_ms: activity["turn_started_ms"].clone(),
        }
    }

    fn works(&self) -> bool {
        WORKING.contains(&self.state.as_str())
    }

    /// The newest work first, and of two that began together the first by name.
    fn newest_first(&self) -> (i64, &str) {
        let began = whole(&self.turn_started_ms)
            .filter(|began| *began != 0)
            .or(self.started_at_ms)
            .unwrap_or(0);
        (-began, &self.persona)
    }

    fn waiting(mut self) -> Self {
        self.state = WAITING.to_string();
        self.headline = "Waiting for you".to_string();
        self.tool = None;
        self.started_at_ms = None;
        self.turn_started_ms = Value::Null;
        self
    }
}

fn whole(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))
}

/// What the apps' badge counts: requests that wait for the owner, things that block on
/// the owner, failures of what tidies up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attention {
    pub count: i64,
    /// The agent each item belongs to, one for each item, empty for an item of nobody's.
    /// `None`: told the old way, as a count and the agents it names.
    pub items: Option<Vec<String>>,
    pub agent_ids: BTreeSet<String>,
}

impl Attention {
    /// One agent for each item of the badge.
    fn each(&self) -> Vec<String> {
        if let Some(items) = &self.items {
            return items.clone();
        }
        let mut named: Vec<String> = self
            .agent_ids
            .iter()
            .filter(|agent| !agent.is_empty())
            .cloned()
            .collect();
        let rest = usize::try_from(self.count).unwrap_or(0);
        let nobody = rest.saturating_sub(named.len());
        named.extend(std::iter::repeat_n(String::new(), nobody));
        named
    }
}

/// The agents of a fleet by their ids, in the order they came.
pub type Fleet = Vec<(String, Shown)>;

fn of<'a>(fleet: &'a [(String, Shown)], agent_id: &str) -> Option<&'a Shown> {
    let mut all = fleet.iter();
    all.find(|(id, _)| id == agent_id).map(|(_, agent)| agent)
}

/// The top-level agent of every agent that may show: itself, or the agent it works under,
/// however many helpers deep. A helper names its parent by id, else by session. One whose
/// parent may not show is its own, and so is every one of helpers that name each other.
fn owners<'a>(listed: &[(&'a str, &'a Shown)]) -> BTreeMap<&'a str, &'a str> {
    let mut alias: BTreeMap<&str, &str> = BTreeMap::new();
    for (agent_id, _) in listed {
        alias.entry(*agent_id).or_insert(*agent_id);
    }
    for (agent_id, agent) in listed {
        if !agent.session.is_empty() {
            alias.entry(agent.session.as_str()).or_insert(*agent_id);
        }
    }
    let agent_of: BTreeMap<&str, &Shown> = listed.iter().copied().collect();
    let parent = |agent_id: &str| -> Option<&'a str> {
        let agent = agent_of.get(agent_id)?;
        if agent.helper_of.is_empty() {
            return None;
        }
        let found = alias.get(agent.helper_of.as_str()).copied()?;
        (found != agent_id).then_some(found)
    };
    let mut owners = BTreeMap::new();
    for (agent_id, _) in listed {
        let mut seen = BTreeSet::from([*agent_id]);
        let mut top = *agent_id;
        while let Some(up) = parent(top) {
            if !seen.insert(up) {
                top = *agent_id;
                break;
            }
            top = up;
        }
        owners.insert(*agent_id, top);
    }
    owners
}

/// What the chip says of a fleet. `seen` are the agents the stream of turns told of, with
/// what their turns show; `roster` is what the Host knows of every agent (one that was
/// seen and is not in it is taken as the stream knew it). Top-level agents only: a helper
/// rolls up into the agent it works under. What needs the owner counts each such agent once
/// that has a badge item or waits, itself or a helper under it, and each badge item of
/// nobody on the chip.
pub fn content(
    seen: &[(String, Shown)],
    roster: &[(String, Shown)],
    attention: &Attention,
    now_ms: i64,
) -> Value {
    let mut all: Vec<(&str, &Shown)> = roster
        .iter()
        .map(|(agent_id, agent)| (agent_id.as_str(), agent))
        .collect();
    for (agent_id, agent) in seen {
        if of(roster, agent_id).is_none() {
            all.push((agent_id, agent));
        }
    }
    let listed: Vec<(&str, &Shown)> = all
        .into_iter()
        .filter(|(_, agent)| agent.listed())
        .collect();
    let is_listed = |agent_id: &str| listed.iter().any(|(id, _)| *id == agent_id);
    let owners = owners(&listed);
    let items = attention.each();
    let flagged: BTreeSet<&str> = items
        .iter()
        .map(String::as_str)
        .filter(|agent| is_listed(agent))
        .collect();
    let other = items.iter().filter(|agent| !is_listed(agent)).count();
    let row_of = |agent_id: &str| -> Row {
        match (
            of(seen, agent_id),
            listed.iter().find(|(id, _)| *id == agent_id),
        ) {
            (Some(agent), _) => Row::of(agent_id, agent),
            (None, Some((_, known))) => {
                let quiet = Shown {
                    session: known.session.clone(),
                    persona: known.persona.clone(),
                    ..Shown::default()
                };
                Row::of(agent_id, &quiet)
            }
            (None, None) => Row::of(agent_id, &Shown::default()),
        }
    };
    // Each top-level agent with the agents under it that the stream told of or the badge
    // names, in the order the agents came.
    let mut teams: Vec<(&str, Vec<&str>)> = Vec::new();
    for (agent_id, _) in &listed {
        if of(seen, agent_id).is_none() && !flagged.contains(agent_id) {
            continue;
        }
        let owner = owners.get(agent_id).copied().unwrap_or(*agent_id);
        match teams.iter_mut().find(|(top, _)| *top == owner) {
            Some((_, members)) => members.push(*agent_id),
            None => teams.push((owner, vec![*agent_id])),
        }
    }
    let mut tops: Vec<(Row, bool)> = Vec::new();
    for (owner, members) in &teams {
        let mut top = row_of(owner);
        let under: Vec<Row> = members
            .iter()
            .filter(|member| *member != owner)
            .map(|member| row_of(member))
            .collect();
        let needs = members.iter().any(|member| flagged.contains(member))
            || under.iter().any(|row| row.state == WAITING)
            || top.state == WAITING;
        let mut busy: Vec<&Row> = under.iter().filter(|row| row.works()).collect();
        busy.sort_by(|a, b| a.newest_first().cmp(&b.newest_first()));
        if let (false, Some(newest)) = (top.works(), busy.first()) {
            top.state.clone_from(&newest.state);
            top.tool = None;
            top.headline = match busy.len() {
                1 => "1 sub-agent working".to_string(),
                several => format!("{several} sub-agents working"),
            };
            top.started_at_ms = newest.started_at_ms;
            top.turn_started_ms = newest.turn_started_ms.clone();
        }
        tops.push((top, needs));
    }
    let needing = tops.iter().filter(|(_, needs)| *needs).count();
    let mut working: Vec<Row> = tops
        .iter()
        .filter(|(top, _)| top.works())
        .map(|(top, _)| top.clone())
        .collect();
    working.sort_by(|a, b| a.newest_first().cmp(&b.newest_first()));
    let mut waiting: Vec<Row> = tops
        .into_iter()
        .filter(|(top, needs)| *needs && !top.works())
        .map(|(top, _)| top)
        .collect();
    waiting.sort_by(|a, b| a.newest_first().cmp(&b.newest_first()));
    let lead = working.first().cloned();
    let rows: Vec<Row> = waiting
        .into_iter()
        .map(Row::waiting)
        .chain(working.iter().cloned())
        .take(MOST_ROWS)
        .collect();
    json!({
        "working": working.len(), "needs_you": other + needing, "decisions": items.len(),
        "lead": lead, "agents": rows, "updated_at_ms": now_ms,
    })
}

/// The push a phone's activity is sent for a state of the chip.
pub fn payload(state: &Value, now_ms: i64) -> Value {
    let now = now_ms.div_euclid(1000);
    json!({
        "aps": {
            "timestamp": now, "event": "update", "content-state": state,
            "stale-date": now + STALE_AFTER_S,
        },
    })
}

/// A state of the chip that is to be pushed now.
#[derive(Debug, Clone, PartialEq)]
pub struct Push {
    pub state: Value,
    /// `10` when more needs the owner than the phone was told, else `5`.
    pub priority: &'static str,
    /// The chip changed its shape, or more needs the owner: not routine.
    pub high: bool,
}

/// What of a state decides whether it is told again: its shape (how many work, how many
/// need the owner, who leads), and what the lead does and who shows in which state.
#[derive(Debug, Clone, PartialEq)]
struct Told {
    shape: (u64, u64, String),
    lead: (Value, Value),
    rows: Vec<(String, String)>,
}

/// Watches what the turns of a fleet show, and says when the chip is to be pushed.
#[derive(Debug, Clone, Default)]
pub struct Pacer {
    /// The agents the stream of turns told of, in the order they were first seen.
    seen: Fleet,
    /// Those whose work is not shown: they are not looked at again.
    quiet: BTreeSet<String>,
    attention: Attention,
    told: Option<Told>,
    told_needs: u64,
    last_ms: i64,
    /// When what was held back is to be looked at again.
    wake_ms: Option<i64>,
}

impl Pacer {
    /// When the pacer is to be woken ([`Pacer::woken`]): a change was held back until then.
    pub fn wake_at(&self) -> Option<i64> {
        self.wake_ms
    }

    /// The chip as it is now.
    pub fn now(&self, roster: &[(String, Shown)], now_ms: i64) -> Value {
        content(&self.seen, roster, &self.attention, now_ms)
    }

    /// An event of the stream of turns. Only what tells an agent's status is looked at.
    /// `roster` is what the Host knows of every agent now.
    pub fn observe(
        &mut self,
        event: &Value,
        roster: &[(String, Shown)],
        now_ms: i64,
    ) -> Option<Push> {
        if event["type"] != "live" {
            return None;
        }
        let ops = event["ops"].as_array()?;
        let status = ops.iter().rfind(|op| op["op"] == "status")?;
        let agent_id = text(&event["agent_id"]);
        if self.quiet.contains(&agent_id) {
            return None;
        }
        let known = of(roster, &agent_id);
        if known.is_some_and(|agent| agent.janitor) {
            self.quiet.insert(agent_id);
            return None;
        }
        let activity = match &status["activity"] {
            activity if truthy(activity) => activity.clone(),
            _ => json!({}),
        };
        let agent = Shown {
            session: text(&event["session"]),
            persona: known.map_or_else(String::new, |agent| agent.persona.clone()),
            helper_of: known.map_or_else(String::new, |agent| agent.helper_of.clone()),
            archived: known.is_some_and(|agent| agent.archived),
            janitor: false,
            activity,
        };
        match self.seen.iter_mut().find(|(id, _)| *id == agent_id) {
            Some((_, seen)) => *seen = agent,
            None => self.seen.push((agent_id, agent)),
        }
        self.consider(roster, now_ms)
    }

    /// The badge changed. Before anybody was seen working and before anything was pushed
    /// it is kept and tells nothing by itself.
    pub fn attention_is(
        &mut self,
        attention: Attention,
        roster: &[(String, Shown)],
        now_ms: i64,
    ) -> Option<Push> {
        self.attention = Attention {
            count: attention.count.max(0),
            ..attention
        };
        if self.seen.is_empty() && self.told.is_none() {
            return None;
        }
        self.consider(roster, now_ms)
    }

    /// The time the pacer asked to be woken at has come.
    pub fn woken(&mut self, roster: &[(String, Shown)], now_ms: i64) -> Option<Push> {
        self.wake_ms = None;
        self.consider(roster, now_ms)
    }

    fn consider(&mut self, roster: &[(String, Shown)], now_ms: i64) -> Option<Push> {
        let state = content(&self.seen, roster, &self.attention, now_ms);
        let lead = &state["lead"];
        let (working, needs) = (
            state["working"].as_u64().unwrap_or(0),
            state["needs_you"].as_u64().unwrap_or(0),
        );
        let rows = state["agents"].as_array().into_iter().flatten();
        let now = Told {
            shape: (working, needs, text(&lead["agent_id"])),
            lead: (lead["headline"].clone(), lead["tool"].clone()),
            rows: rows
                .map(|row| (text(&row["agent_id"]), text(&row["state"])))
                .collect(),
        };
        if self.told.as_ref() == Some(&now) {
            return None;
        }
        let urgent = needs > self.told_needs;
        let reshaped = self
            .told
            .as_ref()
            .is_none_or(|told| told.shape != now.shape);
        // A change of shape waits ten seconds after the last push, routine change fifteen:
        // either way the latest state goes out when the time has come.
        let floor = if reshaped {
            SHAPE_FLOOR_MS.min(EVERY_MS)
        } else {
            EVERY_MS
        };
        if urgent || now_ms - self.last_ms >= floor {
            self.wake_ms = None;
            self.told = Some(now);
            self.told_needs = needs;
            self.last_ms = now_ms;
            return Some(Push {
                state,
                priority: if urgent { "10" } else { "5" },
                high: urgent || reshaped,
            });
        }
        let due = self.last_ms + floor;
        if self.wake_ms.is_none_or(|wake| due < wake) {
            self.wake_ms = Some(due);
        }
        None
    }
}

