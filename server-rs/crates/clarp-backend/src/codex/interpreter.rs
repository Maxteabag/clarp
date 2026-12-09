//! JSONL stream interpreter for Codex turns.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use clarp_kernel::conversation::{Reply, ToolCall, ToolStatus};
use clarp_kernel::live::Glimpse;
use clarp_kernel::turn::{Activity, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::{Value, json};

use crate::own_provider::OwnProvider;
use crate::{ErrorTail, Interpreter, LiveReply, Signal, shorten};
use super::MAX_TOOL_OUTPUT;

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// What a tool call is called in the conversation, and what it was asked, by the kind of item.
fn call_of(item: &Value) -> (String, Value) {
    let kind = text_of(&item["type"]);
    match kind {
        "command_execution" | "local_shell_call" => {
            ("shell".to_string(), json!({ "command": item["command"] }))
        }
        "file_change" | "patch_apply" => (
            "apply_patch".to_string(),
            json!({ "changes": item["changes"] }),
        ),
        "mcp_tool_call" => {
            let name = match (text_of(&item["server"]), text_of(&item["tool"])) {
                ("", "") => kind.to_string(),
                ("", tool) => tool.to_string(),
                (server, tool) => format!("{server}.{tool}"),
            };
            (name, item["arguments"].clone())
        }
        "web_search" | "web_search_call" => {
            ("web_search".to_string(), json!({ "query": item["query"] }))
        }
        other => {
            let name = match text_of(&item["name"]) {
                "" => other,
                name => name,
            };
            (name.to_string(), item["arguments"].clone())
        }
    }
}

/// The cell a conversation shows of a call: what Codex's own reader makes of the item, read
/// while all of it is there (`history::codex_cell`). One call is one row of the conversation
/// here, so its cell is known by the call, also where it only looked at things.
fn cell_of(step: &str, item: &Value, call_id: &str) -> Option<Value> {
    let mut cell = crate::history::codex_cell(step, item)?;
    cell["id"] = Value::from(call_id);
    Some(cell)
}

/// What a finished tool call gave back.
fn result_of(item: &Value) -> String {
    for field in ["aggregated_output", "output"] {
        if let Some(text) = item[field].as_str().filter(|text| !text.is_empty()) {
            return text.to_string();
        }
    }
    if let Some(message) = item["error"]["message"].as_str() {
        return message.to_string();
    }
    match &item["result"] {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Whether a finished tool call went wrong: it says so, or its command did not exit with 0.
fn went_wrong(item: &Value) -> bool {
    matches!(text_of(&item["status"]), "failed" | "declined" | "error")
        || item["exit_code"].as_i64().is_some_and(|code| code != 0)
}

pub struct CodexInterpreter {
    turn: u64,
    /// The turn's own name: what the ids of its pieces are built from.
    name: String,
    /// The tool calls of this turn, by Codex's item id.
    tools: BTreeMap<String, ToolCall>,
    activity: Option<Activity>,
    /// Codex said the turn is complete.
    completed: bool,
    /// What Codex said went wrong.
    failure: Option<String>,
    stderr: ErrorTail,
    ended: bool,
    /// The calls those who watch the turn were shown, by Codex's item id.
    shown: BTreeSet<String>,
    /// The thread the turn runs in, once Codex said.
    thread: Option<String>,
    /// Where Codex keeps its rollouts: where the model that answered is read when the turn
    /// is complete (Codex's events do not name it). `None`: not read.
    sessions: Option<std::path::PathBuf>,
    /// The provider the turn must run on, for an agent bound to one.
    bound: Option<Bound>,
}

/// What an interpreter of a turn bound to a provider knows of it. `codex exec --json` does not
/// say which provider it runs on; its rollout does (`session_meta`, and the settings each turn
/// is given), so the rollout is read as the turn goes.
struct Bound {
    own: OwnProvider,
    /// The thread's rollout, once it was found.
    rollout: Option<PathBuf>,
    /// The turn was stopped for running on another provider: nothing it says after is taken.
    halted: bool,
    /// What the turn runs on was read, and is the agent's provider. A turn of a lane is
    /// verified by the lane, which holds Codex to the provider it names for the thread.
    verified: bool,
    /// What the turn said of its items before its provider was verified: taken once it is,
    /// and never if it cannot be.
    held: Vec<(Value, i64)>,
    /// When the turn said its first item, by its record: how long its rollout has had to
    /// name a provider. A first turn's rollout may be written late; its items come after.
    began: Option<i64>,
}

/// How long a bound exec turn may go on, from its first item, with a rollout in the agent's
/// home that names no provider: Codex names it as the thread begins, so a rollout that says
/// nothing of it this long is not to be trusted, and the turn is stopped.
pub(super) const VERIFY_WITHIN_MS: i64 = 3_000;
/// How long it may go on, from its first item, with no rollout in the agent's home at all:
/// Codex may flush a first turn's rollout late, but one that is still not there is being
/// written in another `CODEX_HOME`, and every round-trip and tool of the turn would go to
/// another provider. It is stopped. A shorter turn is judged when its process is gone.
pub(super) const FIND_WITHIN_MS: i64 = 30_000;

/// What the ids of Codex's live items begin with. The turn follows it: `codex exec` numbers a
/// turn's items from `item_0` every turn ([`CodexInterpreter::live_id`]).
const SHOWN: &str = "cx";

impl CodexInterpreter {
    /// The id of a live item of this turn: unique to the turn, so that an item of one turn
    /// never takes the place of another turn's (`cx:item_0` in every turn before 25 Nov 2026).
    /// The same on a replay of the spool, since the turn is. An app-server lane's items carry
    /// ids of their own that do not repeat (a message `msg_…`, a command `exec-<uuid>`), and are
    /// named the same way.
    fn live_id(&self, raw: &str) -> String {
        format!("{SHOWN}:{}:{raw}", self.turn)
    }

    pub fn new(turn: u64, name: &str) -> Self {
        let home = std::env::var_os("HOME").map_or_else(|| "/".into(), std::path::PathBuf::from);
        let sessions = crate::transit::tool_home("codex", &home).join("sessions");
        Self::reading(turn, name, Some(sessions))
    }

    /// One that reads the model that answered from the rollouts under `sessions`.
    pub fn reading(turn: u64, name: &str, sessions: Option<std::path::PathBuf>) -> Self {
        Self {
            turn,
            name: name.to_string(),
            tools: BTreeMap::new(),
            activity: None,
            completed: false,
            failure: None,
            stderr: ErrorTail::default(),
            ended: false,
            shown: BTreeSet::new(),
            thread: None,
            sessions,
            bound: None,
        }
    }

    /// One that holds the turn to the provider of an agent bound to one of its own: a turn
    /// whose rollout names another provider is stopped ([`Signal::Halt`]) and fails as a
    /// provider mismatch, and nothing it says from then on is taken.
    #[must_use]
    pub fn bound_to(mut self, own: OwnProvider) -> Self {
        self.bound = Some(Bound {
            own,
            rollout: None,
            halted: false,
            verified: false,
            held: Vec::new(),
            began: None,
        });
        self
    }

    /// Reads what the turn's rollout says of its provider, where it can be read yet: a
    /// provider that is not the agent's halts the turn. Answers whether it is halted.
    fn held_to_provider(&mut self, out: &mut Vec<Signal>) -> bool {
        let Some(bound) = self.bound.as_mut() else {
            return false;
        };
        if bound.halted {
            return true;
        }
        let Some(thread) = self.thread.as_deref() else {
            return false;
        };
        if bound.rollout.is_none() {
            bound.rollout = crate::past::codex_rollout(&bound.own.sessions(), thread);
        }
        let Some(rollout) = bound.rollout.as_deref() else {
            return false;
        };
        let named = crate::own_provider::named_providers(rollout);
        let Some(other) = named.iter().find(|named| **named != bound.own.provider) else {
            bound.verified |= !named.is_empty();
            return false;
        };
        bound.halted = true;
        bound.held.clear();
        self.failure = Some(bound.own.ran_on(other));
        out.push(Signal::Halt);
        true
    }

    /// A bound turn with no provider read for it fails closed: it is not known to have run on
    /// the agent's provider, and what it said is not taken. `running`: its process is still
    /// there, and is stopped.
    fn unverified(&mut self, out: &mut Vec<Signal>, running: bool) {
        let Some(bound) = self.bound.as_mut() else {
            return;
        };
        bound.halted = true;
        bound.held.clear();
        // What went wrong before it is kept below the mismatch's words: a provider that
        // refused the turn (a 401, say) is what the owner needs to see to put it right.
        let earlier = self.failure.take().or_else(|| self.stderr.text());
        let words = bound.own.unverified();
        self.failure = Some(match earlier.filter(|said| !said.trim().is_empty()) {
            Some(said) => format!("{words}\n\n{said}"),
            None => words,
        });
        if running {
            out.push(Signal::Halt);
        }
    }

    /// The final verdict on a bound turn whose process is gone: its rollout is read once more.
    /// Another provider, or none named, fails it; its own takes what it said, held till now.
    fn judged_at_exit(&mut self, out: &mut Vec<Signal>) {
        let waits = self
            .bound
            .as_ref()
            .is_some_and(|bound| !bound.halted && !bound.verified);
        if !waits {
            return;
        }
        if self.held_to_provider(out) {
            // Its process is gone already: there is nothing left to stop.
            if out.last() == Some(&Signal::Halt) {
                out.pop();
            }
            return;
        }
        let Some(bound) = self.bound.as_mut() else {
            return;
        };
        if !bound.verified {
            self.unverified(out, false);
            return;
        }
        for (event, t) in std::mem::take(&mut bound.held) {
            self.take(&event, t, out);
        }
    }

    fn moved(&mut self, activity: Activity, out: &mut Vec<Signal>) {
        if self.activity.as_ref() != Some(&activity) {
            self.activity = Some(activity.clone());
            out.push(Signal::Moved(activity));
        }
    }

    fn on_line(&mut self, line: &str, t: i64, out: &mut Vec<Signal>) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return; // not one of its events: a line some tool of its printed
        };
        if self.bound.as_ref().is_some_and(|bound| bound.halted) {
            return; // stopped for its provider: nothing it says is the agent's
        }
        let kind = text_of(&event["type"]);
        if kind == "thread.started" {
            let thread = text_of(&event["thread_id"]).trim();
            if !thread.is_empty() {
                self.thread = Some(thread.to_string());
            }
        }
        // A turn bound to a provider is held to it before anything it says is taken: when it
        // begins, before every item, and before it is complete.
        let checks = matches!(
            kind,
            "turn.started" | "item.started" | "item.completed" | "turn.completed"
        );
        if checks && self.held_to_provider(out) {
            return;
        }
        if let Some(bound) = self.bound.as_mut() {
            // Only a lane prints this, and a lane verified its thread's provider itself.
            if kind == "steer.open" {
                bound.verified = true;
            }
            if kind.starts_with("item.") {
                bound.began.get_or_insert(t);
            }
            if !bound.verified {
                // Not verified within the time its rollout had to name a provider: stopped, and
                // what it said is not taken. Before that, what it says waits; its end too, as
                // Codex may say it before its rollout is flushed: the verdict is then given
                // when its process is gone.
                let window = if bound.rollout.is_some() {
                    VERIFY_WITHIN_MS
                } else {
                    FIND_WITHIN_MS
                };
                let late = bound
                    .began
                    .is_some_and(|began| t.saturating_sub(began) >= window);
                if late && kind.starts_with("item.") {
                    self.unverified(out, true);
                    return;
                }
                if kind.starts_with("item.") || kind == "turn.completed" {
                    bound.held.push((event, t));
                    return;
                }
            }
            if bound.verified && !bound.held.is_empty() {
                for (event, t) in std::mem::take(&mut bound.held) {
                    self.take(&event, t, out);
                }
            }
        }
        self.take(&event, t, out);
    }

    /// What one of Codex's events means, once it may be taken.
    fn take(&mut self, event: &Value, t: i64, out: &mut Vec<Signal>) {
        let kind = text_of(&event["type"]);
        match kind {
            "thread.started" => {
                let thread = text_of(&event["thread_id"]).trim();
                if !thread.is_empty() {
                    self.thread = Some(thread.to_string());
                    out.push(Signal::Bound {
                        backend_session: thread.to_string(),
                    });
                }
            }
            "turn.started" => self.moved(Activity::Thinking, out),
            step @ ("item.started" | "item.updated" | "item.completed") => {
                self.on_item(step, &event["item"], t, out);
            }
            "turn.completed" => {
                self.completed = true;
                // The model that answered: what the rollout's context of the turn says.
                let model = self
                    .sessions
                    .as_deref()
                    .zip(self.thread.as_deref())
                    .and_then(|(sessions, thread)| crate::past::codex_rollout(sessions, thread))
                    .and_then(|rollout| crate::past::codex_turn_model(&rollout));
                if let Some(model) = model {
                    out.push(Signal::Model(model));
                }
                let count = |field: &str| event["usage"][field].as_u64();
                // Codex counts on from turn to turn of a thread: what it says here is what the
                // whole thread has taken so far (a first turn said 87,566 in, the next turn of
                // the same thread 131,412: the recordings in `tests/fixtures`).
                if let (Some(tokens_in), Some(tokens_out)) =
                    (count("input_tokens"), count("output_tokens"))
                {
                    out.push(Signal::Total {
                        tokens_in,
                        tokens_out,
                    });
                    if tokens_in > 0 {
                        out.push(Signal::Context { tokens: tokens_in });
                    }
                }
                // The answer is whole when nothing went wrong on the way, the turn was not
                // halted for its provider, and none of its calls still runs.
                let halted = self.bound.as_ref().is_some_and(|bound| bound.halted);
                let running = self
                    .tools
                    .values()
                    .any(|call| call.status == ToolStatus::Running);
                if self.failure.is_none() && !halted && !running && !self.ended {
                    out.push(Signal::Answered);
                }
            }
            "turn.failed" | "thread.error" | "error" => {
                let said = match &event["error"] {
                    Value::String(message) => message.as_str(),
                    error => match text_of(&error["message"]) {
                        "" => text_of(&event["message"]),
                        message => message,
                    },
                };
                // The words of a provider mismatch win over whatever was said before them:
                // such a turn is never tried again, and an earlier word could make it so.
                let mismatch = clarp_kernel::failures::classify_error(said)
                    == clarp_kernel::failures::PROVIDER_MISMATCH;
                if (self.failure.is_none() || mismatch) && !said.trim().is_empty() {
                    self.failure = Some(shorten(said.trim(), 600));
                }
            }
            _ => {}
        }
    }

    /// What those who watch the turn are shown of an item. Codex says an item when it begins
    /// and when it is whole, and nothing in between: a command is shown from when it starts,
    /// with what it printed when it ends; what the model thought and said is shown whole.
    fn show(&mut self, done: bool, item: &Value, out: &mut Vec<Signal>) {
        let raw = text_of(&item["id"]);
        if raw.is_empty() {
            return;
        }
        let id = self.live_id(raw);
        let mut glimpse = |glimpse: Glimpse| out.push(Signal::Glimpse(glimpse));
        match text_of(&item["type"]) {
            "agent_message" => {
                let text = match text_of(&item["text"]) {
                    "" => text_of(&item["message"]),
                    text => text,
                };
                if text.trim().is_empty() {
                    return;
                }
                glimpse(Glimpse::Message {
                    id: id.clone(),
                    text: text.to_string(),
                    row: Some(format!("r-{}-{raw}", self.name)),
                });
                if done {
                    glimpse(Glimpse::Done { id });
                }
            }
            "reasoning" => {
                glimpse(Glimpse::Reasoning {
                    id: id.clone(),
                    text: text_of(&item["text"]).to_string(),
                });
                if done {
                    glimpse(Glimpse::Done { id });
                }
            }
            "context_compaction" => glimpse(Glimpse::Compacting {
                prefix: SHOWN.to_string(),
                over: done,
            }),
            // Its plan, whole each time: every step with whether it is done.
            "todo_list" => {
                let steps: Vec<Value> = item["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|step| {
                        let status = match step["completed"].as_bool() {
                            Some(true) => "completed",
                            _ => "pending",
                        };
                        json!({"text": text_of(&step["text"]), "status": status})
                    })
                    .collect();
                glimpse(Glimpse::Plan {
                    prefix: SHOWN.to_string(),
                    steps: Value::Array(steps),
                });
            }
            "error" | "" => {}
            _ => {
                // A call is shown once when it is first seen, under the id its row in the
                // conversation has, and settled when it is whole.
                if self.shown.insert(raw.to_string()) {
                    let (name, input) = call_of(item);
                    glimpse(Glimpse::Tool {
                        id: id.clone(),
                        call_id: format!("c-{}-{raw}", self.name),
                        name,
                        input,
                        whole: true,
                    });
                }
                if done {
                    glimpse(Glimpse::Returned {
                        id,
                        content: Value::String(result_of(item)),
                        failed: went_wrong(item),
                        exit_code: item["exit_code"].as_i64(),
                    });
                }
            }
        }
    }

    fn on_item(&mut self, step: &str, item: &Value, t: i64, out: &mut Vec<Signal>) {
        let id = text_of(&item["id"]);
        let done = step == "item.completed";
        self.show(done, item, out);
        match text_of(&item["type"]) {
            "agent_message" => {
                let text = match text_of(&item["text"]) {
                    "" => text_of(&item["message"]),
                    text => text,
                };
                if text.trim().is_empty() {
                    return;
                }
                let reply = format!("r-{}-{id}", self.name);
                if done {
                    out.push(Signal::Reply(Reply {
                        origin: clarp_kernel::turn::Origin::User,
                        id: reply,
                        turn: self.turn,
                        text: text.to_string(),
                        trace_id: None,
                        ..Reply::default()
                    }));
                    self.moved(Activity::Thinking, out);
                } else {
                    self.moved(Activity::Responding, out);
                    out.push(Signal::Live(LiveReply {
                        id: reply,
                        text: text.to_string(),
                    }));
                }
            }
            "reasoning" => self.moved(Activity::Thinking, out),
            "context_compaction" => {
                let now = if done {
                    Activity::Thinking
                } else {
                    Activity::Compacting
                };
                self.moved(now, out);
            }
            // Codex on its own configuration, and its plan: nothing the conversation holds.
            "error" | "todo_list" | "" => {}
            _ if id.is_empty() => {}
            _ if done => {
                let (name, input) = call_of(item);
                let call = self
                    .tools
                    .entry(id.to_string())
                    .or_insert_with(|| ToolCall {
                        origin: clarp_kernel::turn::Origin::User,
                        id: format!("c-{}-{id}", self.name),
                        turn: self.turn,
                        name,
                        input,
                        status: ToolStatus::Running,
                        output: None,
                        started_at_ms: t,
                        ended_at_ms: None,
                        ..ToolCall::default()
                    });
                if call.status != ToolStatus::Running {
                    return; // told twice
                }
                call.status = if went_wrong(item) {
                    ToolStatus::Error
                } else {
                    ToolStatus::Ok
                };
                call.output = Some(shorten(&result_of(item), MAX_TOOL_OUTPUT));
                call.ended_at_ms = Some(t);
                call.cell = cell_of("item.completed", item, &call.id);
                out.push(Signal::Tool(call.clone()));
                self.moved(Activity::Thinking, out);
            }
            _ => {
                if self.tools.contains_key(id) {
                    return; // an update of a call that is known: nothing new to store
                }
                let (name, input) = call_of(item);
                let call_id = format!("c-{}-{id}", self.name);
                let call = ToolCall {
                    origin: clarp_kernel::turn::Origin::User,
                    cell: cell_of("item.started", item, &call_id),
                    id: call_id,
                    turn: self.turn,
                    name: name.clone(),
                    input,
                    status: ToolStatus::Running,
                    output: None,
                    started_at_ms: t,
                    ended_at_ms: None,
                    ..ToolCall::default()
                };
                self.tools.insert(id.to_string(), call.clone());
                out.push(Signal::Tool(call));
                self.moved(Activity::Tool { name }, out);
            }
        }
    }

    fn on_exit(&mut self, code: Option<i32>, signal: Option<i32>, out: &mut Vec<Signal>) {
        if self.ended {
            return;
        }
        self.judged_at_exit(out);
        self.ended = true;
        // A tool that still runs when the process goes is left as it is: what becomes of
        // it follows from how the turn ended, which is the Host's to say.
        let halted = self.bound.as_ref().is_some_and(|bound| bound.halted);
        let stopped_for_provider = if halted { self.failure.take() } else { None };
        let outcome = if let Some(reason) = stopped_for_provider {
            // Stopped for running on another provider: that is how it ended, whatever signal
            // ended it.
            RunOutcome::Failed { reason }
        } else if let Some(signal) = signal {
            RunOutcome::Interrupted {
                reason: format!("codex was ended by signal {signal}"),
            }
        } else if let Some(reason) = self.failure.take() {
            RunOutcome::Failed { reason }
        } else if code != Some(0) {
            RunOutcome::Failed {
                reason: self
                    .stderr
                    .text()
                    .unwrap_or_else(|| format!("codex exited with code {}", code.unwrap_or(-1))),
            }
        } else if !self.completed {
            RunOutcome::Failed {
                reason: self
                    .stderr
                    .text()
                    .unwrap_or_else(|| "codex ended without completing its turn".to_string()),
            }
        } else {
            RunOutcome::Completed
        };
        out.push(Signal::Ended(outcome));
    }
}

impl Interpreter for CodexInterpreter {
    fn on_record(&mut self, record: &Record, out: &mut Vec<Signal>) {
        match &record.entry {
            // A lane names a thread it resumes here, and prints no `thread.started` for it.
            Entry::Shim(ShimEvent::Session { id }) if self.thread.is_none() && !id.is_empty() => {
                self.thread = Some(id.clone());
            }
            Entry::Out(line) => self.on_line(line, record.t, out),
            Entry::Err(line) => self.stderr.push(line),
            Entry::Shim(ShimEvent::Exited { code, signal }) => {
                self.on_exit(*code, *signal, out);
            }
            Entry::Shim(_) | Entry::Hook { .. } => {}
        }
    }
}
