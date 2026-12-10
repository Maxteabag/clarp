use std::collections::{BTreeMap, BTreeSet};

use clarp_kernel::conversation::{Reply, ToolCall, ToolStatus};
use clarp_kernel::live::Glimpse;
use clarp_kernel::turn::{Activity, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::Value;

use crate::{ErrorTail, Interpreter, LiveReply, Signal, shorten};
use super::*;

/// The figure that says only how much in all: no usage of a step's own.
const TOTAL: &str = "total_tokens";

/// The figures of a usage Antigravity tells, under the names the Python Host gives them, as
/// its `int()` reads each: a whole number, a fraction cut to one, or a text of one; what is
/// none of these, or a truth, is left out.
fn figures(usage: &Value) -> Vec<(&'static str, i128)> {
    const NAMES: [(&str, &str); 5] = [
        ("input_tokens", "input_tokens"),
        ("output_tokens", "output_tokens"),
        ("thinking_tokens", "thinking_tokens"),
        ("cache_read_tokens", "cache_read_input_tokens"),
        ("total_tokens", TOTAL),
    ];
    let mut read = Vec::new();
    for (written, named) in NAMES {
        let figure = match &usage[written] {
            Value::Number(number) => number
                .as_i64()
                .map(i128::from)
                .or_else(|| number.as_u64().map(i128::from))
                .or_else(|| number.as_f64().filter(|value| value.is_finite()).map(cut)),
            Value::String(text) => clarp_kernel::python::int(text),
            _ => None,
        };
        if let Some(figure) = figure {
            read.push((named, figure));
        }
    }
    read
}

/// A fraction cut to the whole number below it, toward nothing, as `int()` cuts one.
#[allow(clippy::cast_possible_truncation)]
fn cut(value: f64) -> i128 {
    value.trunc() as i128
}

/// What steps took, figure by figure.
#[derive(Debug, Default, Clone, Copy)]
struct Took {
    any: bool,
    input: i128,
    output: i128,
    thinking: i128,
    cache_read: i128,
}

impl Took {
    fn add(&mut self, figures: &[(&'static str, i128)]) {
        self.any = true;
        for (name, figure) in figures {
            match *name {
                "input_tokens" => self.input += figure,
                "output_tokens" => self.output += figure,
                "thinking_tokens" => self.thinking += figure,
                "cache_read_input_tokens" => self.cache_read += figure,
                _ => {}
            }
        }
    }

    /// What went in (cache reads with it) and what came out (what the model thought is billed
    /// as what it wrote), as the Python Host counts a turn of any tool.
    fn tokens(self) -> (u64, u64) {
        let whole = |figure: i128| u64::try_from(figure.max(0)).unwrap_or(u64::MAX);
        (
            whole(self.input + self.cache_read),
            whole(self.output + self.thinking),
        )
    }
}

pub struct AgyInterpreter {
    turn: u64,
    /// The turn's own name: what the ids of its pieces are built from.
    name: String,
    /// The conversation was named to the Host.
    bound: bool,
    /// What the agent said in each step in which it answered, by the step's number.
    said: BTreeMap<u64, String>,
    /// The steps whose message is in the conversation.
    written: BTreeSet<u64>,
    /// The completed messages concatenated in the order they were emitted.
    written_text: String,
    /// The start of the last completed message in `written_text`.
    last_written_at: usize,
    /// The tool calls of this turn, by the id Antigravity or their step gives them.
    tools: BTreeMap<String, ToolCall>,
    activity: Option<Activity>,
    /// What the steps said they took, added up, by figure: each step counted once, by the
    /// first of its updates that said anything of what it took.
    took: Took,
    /// The steps whose usage is counted, by their index as the Python Host writes it.
    counted: BTreeSet<String>,
    /// The lines that are not taken twice: a DONE, a tool's step, the first line and the result,
    /// each by the digest of it as written, keys in order (a tool's step can carry all the tool
    /// printed: the line itself is not kept a second time).
    seen: BTreeSet<String>,
    /// Antigravity said how the turn ended: well, or with what went wrong.
    result: Option<Result<(), String>>,
    stderr: ErrorTail,
    ended: bool,
}

impl AgyInterpreter {
    pub fn new(turn: u64, name: &str) -> Self {
        Self {
            turn,
            name: name.to_string(),
            bound: false,
            said: BTreeMap::new(),
            written: BTreeSet::new(),
            written_text: String::new(),
            last_written_at: 0,
            tools: BTreeMap::new(),
            activity: None,
            took: Took::default(),
            counted: BTreeSet::new(),
            seen: BTreeSet::new(),
            result: None,
            stderr: ErrorTail::default(),
            ended: false,
        }
    }

    fn moved(&mut self, activity: Activity, out: &mut Vec<Signal>) {
        if self.activity.as_ref() != Some(&activity) {
            self.activity = Some(activity.clone());
            out.push(Signal::Moved(activity));
        }
    }

    /// The conversation's name, the first time it is said: on the first line, on a step,
    /// or with the result.
    fn bind(&mut self, named: &Value, out: &mut Vec<Signal>) {
        let conversation = text_of(named).trim();
        if !self.bound && !conversation.is_empty() {
            self.bound = true;
            out.push(Signal::Bound {
                backend_session: conversation.to_string(),
            });
        }
    }

    fn on_line(&mut self, line: &str, t: i64, out: &mut Vec<Signal>) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return; // not one of its events: a line some tool of its printed
        };
        if self.result.is_some() {
            return; // nothing after the result is of the turn
        }
        // A line Antigravity tells again word for word is told once: a step that is done, a
        // tool's step, the first line and the result each happen once.
        let update = &event["step_update"];
        let once = matches!(text_of(&event["event"]), "init" | "result")
            || update["state"] == "DONE"
            || update["step_type"] == "tool";
        if once && !self.seen.insert(clarp_kernel::live_call::digest(&event)) {
            return;
        }
        match text_of(&event["event"]) {
            "init" => {
                self.bind(&event["conversation_id"], out);
                let model = text_of(&event["init"]["model"]).trim();
                if !model.is_empty() {
                    out.push(Signal::Model(model.to_string()));
                }
                self.moved(Activity::Thinking, out);
            }
            "step_update" => {
                let update = &event["step_update"];
                match &update["conversation_id"] {
                    Value::Null => self.bind(&event["conversation_id"], out),
                    named => self.bind(named, out),
                }
                self.on_step(update, t, out);
            }
            "result" => self.on_result(&event["result"], out),
            _ => {}
        }
    }

    fn on_step(&mut self, update: &Value, t: i64, out: &mut Vec<Signal>) {
        let done = text_of(&update["state"]).eq_ignore_ascii_case("DONE");
        if done {
            // A step is counted once, by the first of its updates that says what it took (an
            // explicit nothing included); one without an index is a step of its own.
            let figures = figures(&update["usage"]);
            let usable = figures.iter().any(|(name, _)| *name != TOTAL);
            let key = match &update["step_index"] {
                Value::Null => None,
                Value::String(index) => Some(index.clone()),
                index => Some(clarp_kernel::python::repr(index)),
            };
            if usable && key.is_none_or(|key| self.counted.insert(key)) {
                self.took.add(&figures);
            }
        }
        let step = update["step_index"].as_u64();
        match text_of(&update["step_type"]) {
            "agent_response" => {
                let Some(step) = step else {
                    return;
                };
                let piece = text_of(&update["text_delta"]);
                let said = self.said.entry(step).or_default();
                said.push_str(piece);
                let said = said.clone();
                let reply = format!("r-{}-{step}", self.name);
                let shown = format!("{SHOWN}:{}:{step}", self.turn);
                if !said.trim().is_empty() && !piece.is_empty() {
                    out.push(Signal::Glimpse(Glimpse::Message {
                        id: shown.clone(),
                        text: said.clone(),
                        row: Some(reply.clone()),
                    }));
                }
                if !done {
                    if !piece.is_empty() {
                        self.moved(Activity::Responding, out);
                        out.push(Signal::Live(LiveReply {
                            id: reply,
                            text: said,
                        }));
                    }
                    return;
                }
                // The step is over: what was said in it is a message of the conversation.
                if !said.trim().is_empty() && self.written.insert(step) {
                    out.push(Signal::Glimpse(Glimpse::Done { id: shown }));
                    self.last_written_at = self.written_text.len();
                    self.written_text.push_str(&said);
                    out.push(Signal::Reply(Reply {
                        origin: clarp_kernel::turn::Origin::User,
                        id: reply,
                        turn: self.turn,
                        text: said,
                        trace_id: None,
                        ..Reply::default()
                    }));
                }
                self.moved(Activity::Thinking, out);
            }
            "tool" => self.on_tool(update, done, t, out),
            "checkpoint" => self.moved(Activity::Thinking, out),
            _ => {}
        }
    }

    fn on_tool(&mut self, update: &Value, done: bool, t: i64, out: &mut Vec<Signal>) {
        let info = &update["tool_info"];
        // The call's own id where it has one, else its step: a step is one call.
        let raw = match (text_of(&info["id"]), text_of(&update["tool_call_id"])) {
            ("", "") => match update["step_index"].as_u64() {
                Some(step) => format!("step-{step}"),
                None => return,
            },
            ("", id) | (id, _) => id.to_string(),
        };
        let theirs = match text_of(&update["tool_name"]) {
            "" => text_of(&info["name"]),
            name => name,
        };
        let name = tool_name(theirs);
        let input = tool_input(&name, &info["parameters"]);
        let call_id = format!("c-{}-{raw}", self.name);
        let shown = format!("{SHOWN}:{}:{raw}", self.turn);
        if !self.tools.contains_key(&raw) {
            let call = ToolCall {
                origin: clarp_kernel::turn::Origin::User,
                id: call_id.clone(),
                turn: self.turn,
                name: name.clone(),
                input: input.clone(),
                status: ToolStatus::Running,
                output: None,
                started_at_ms: t,
                ended_at_ms: None,
                ..ToolCall::default()
            };
            self.tools.insert(raw.clone(), call.clone());
            out.push(Signal::Glimpse(Glimpse::Tool {
                id: shown.clone(),
                call_id,
                name: name.clone(),
                input,
                whole: true,
            }));
            out.push(Signal::Tool(call));
            self.moved(Activity::Tool { name }, out);
        }
        if !done {
            return;
        }
        let Some(call) = self.tools.get_mut(&raw) else {
            return;
        };
        if call.status != ToolStatus::Running {
            return; // told twice
        }
        let said_wrong = match &info["error"] {
            Value::Null | Value::Bool(false) => false,
            Value::String(said) => !said.is_empty(),
            _ => true,
        };
        let (came_back, exit_code) = match (&info["output"], &info["error"]) {
            (Value::String(output), _) if !output.is_empty() => came_back(output),
            (_, Value::String(error)) => (error.clone(), None),
            _ => (String::new(), None),
        };
        // A command that ended with another code than nought went wrong, whatever else is said.
        let failed = said_wrong || exit_code.is_some_and(|code| code != 0);
        call.status = if failed {
            ToolStatus::Error
        } else {
            ToolStatus::Ok
        };
        call.output = Some(shorten(&came_back, MAX_TOOL_OUTPUT));
        call.ended_at_ms = Some(t);
        out.push(Signal::Glimpse(Glimpse::Returned {
            id: shown,
            content: Value::String(came_back),
            failed,
            exit_code,
        }));
        out.push(Signal::Tool(call.clone()));
        self.moved(Activity::Thinking, out);
    }

    /// The turn's last line: how it ended, what the agent's answer is, and what it took.
    /// A turn Antigravity refuses before it opens a conversation (a login it does not
    /// take) says so here too, with no conversation named.
    fn on_result(&mut self, result: &Value, out: &mut Vec<Signal>) {
        self.bind(&result["conversation_id"], out);
        let status = text_of(&result["status"]);
        let wrong = text_of(&result["error"]).trim();
        if !status.eq_ignore_ascii_case("SUCCESS") || !wrong.is_empty() {
            let why = if wrong.is_empty() {
                "provider turn failed"
            } else {
                wrong
            };
            let status = if status.is_empty() { "unknown" } else { status };
            self.result = Some(Err(shorten(&format!("status={status}: {why}"), 600)));
            return;
        }
        // A result can echo the last completed message or concatenate all completed
        // messages of this turn. Those messages already own their rows and speech.
        let response = text_of(&result["response"]);
        let trimmed = response.trim();
        if !trimmed.is_empty()
            && trimmed != self.written_text[self.last_written_at..].trim()
            && trimmed != self.written_text.trim()
        {
            out.push(Signal::Reply(Reply {
                origin: clarp_kernel::turn::Origin::User,
                id: format!("r-{}-result", self.name),
                turn: self.turn,
                text: response.to_string(),
                trace_id: None,
                ..Reply::default()
            }));
        }
        // What the turn took: the sum of what its steps say they took. The result's own count
        // is no turn's where a conversation is continued: it is what the whole conversation
        // has taken so far (four calls in one conversation on 17 Nov 2026 said 8,805, 13,774,
        // 18,950 and 24,431 tokens in, for steps of 8,805, 4,969, 5,176 and 5,481). It is
        // taken only where no step said anything (the Python Host's rule since its PR 413).
        let took = if self.took.any {
            Some(self.took)
        } else {
            let terminal = figures(&result["usage"]);
            let mut took = Took::default();
            took.add(&terminal);
            (!terminal.is_empty()).then_some(took)
        };
        if let Some(took) = took {
            let (tokens_in, tokens_out) = took.tokens();
            out.push(Signal::Usage {
                tokens_in,
                tokens_out,
            });
        }
        self.result = Some(Ok(()));
    }

    fn on_exit(&mut self, code: Option<i32>, signal: Option<i32>, out: &mut Vec<Signal>) {
        if self.ended {
            return;
        }
        self.ended = true;
        let said = |fallback: String| self.stderr.text().unwrap_or(fallback);
        let outcome = if let Some(signal) = signal {
            RunOutcome::Interrupted {
                reason: format!("agy was ended by signal {signal}"),
            }
        } else if let Some(Err(reason)) = &self.result {
            RunOutcome::Failed {
                reason: reason.clone(),
            }
        } else if code != Some(0) {
            RunOutcome::Failed {
                reason: said(format!("agy exited with code {}", code.unwrap_or(-1))),
            }
        } else if self.result.is_none() {
            RunOutcome::Failed {
                reason: said("agy ended without saying how its turn ended".to_string()),
            }
        } else {
            RunOutcome::Completed
        };
        out.push(Signal::Ended(outcome));
    }
}

impl Interpreter for AgyInterpreter {
    fn on_record(&mut self, record: &Record, out: &mut Vec<Signal>) {
        match &record.entry {
            Entry::Out(line) => self.on_line(line, record.t, out),
            Entry::Err(line) => self.stderr.push(line),
            Entry::Shim(ShimEvent::Exited { code, signal }) => {
                self.on_exit(*code, *signal, out);
            }
            Entry::Shim(_) | Entry::Hook { .. } => {}
        }
    }
}
