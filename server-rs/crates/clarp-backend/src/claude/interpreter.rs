//! Stream-json interpreter for Claude Code turns.

use std::collections::{BTreeMap, HashMap, HashSet};

use clarp_kernel::conversation::{Reply, ToolCall, ToolStatus};
use clarp_kernel::failures;
use clarp_kernel::live::Glimpse;
use clarp_kernel::turn::{Activity, ProviderRetry, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::Value;

use crate::{ErrorTail, Interpreter, LiveReply, Signal, shorten};
use super::shown::{Draft, ResultFacts, SHOWN, Shown};
use super::{MAX_TOOL_OUTPUT, USAGE_LIMIT, text_of};

pub struct ClaudeInterpreter {
    turn: u64,
    /// The turn's own name, for the ids of pieces the tool does not name.
    name: String,
    session: Option<String>,
    /// The activity last reported, so that only a change is reported.
    activity: Option<Activity>,
    draft: Option<Draft>,
    /// The keyed messages that arrive piece by piece. A later snapshot can name them even
    /// after their draft settled. Keyless snapshots belong only to the current draft.
    streamed: HashSet<String>,
    replies: u32,
    /// How many replies each message has become. One, unless the tool goes on with a message
    /// after something already answered it: what comes then is a reply of its own.
    told: HashMap<String, u32>,
    /// Every tool call of this turn, as it stands.
    tools: BTreeMap<String, ToolCall>,
    helpers: BTreeMap<String, Value>,
    /// The work this turn left running in the background and has not heard the end of: the
    /// call that began it, and the task id Claude Code gave it. Claude Code waits for such
    /// work after its result and answers again when it is done, in the same process.
    background: BTreeMap<String, String>,
    /// The tool calls whose start was reported as an activity.
    announced: HashSet<String>,
    usage_limit: bool,
    /// When the account has usage again, where the refusal said so.
    resets_at_ms: Option<i64>,
    /// What Claude Code itself said went wrong, in the place where the agent would have spoken.
    api_error: Option<String>,
    result: Option<ResultFacts>,
    stderr: ErrorTail,
    ended: bool,
    /// What those who watch the turn are shown of it.
    shown: Shown,
    /// A row's first visible item keeps its name even when an empty draft was discarded.
    live_items: HashMap<String, String>,
    nested_shown: HashMap<String, Shown>,
}

/// When the window a refusal names begins anew, in milliseconds: its `resetsAt`, or that of
/// the window by its name, in seconds since 1970.
fn resets_at(info: &Value, window: &str) -> Option<i64> {
    let seconds = info["resetsAt"]
        .as_f64()
        .or_else(|| info["unifiedWindows"][window]["resetsAt"].as_f64())?;
    let ms = (seconds * 1_000.0).round();
    (ms.is_finite() && ms > 0.0 && ms < 1e15).then_some(ms as i64)
}

/// The text of a tool result, which is a string or a list of blocks.
fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| text_of(&block["type"]) == "text")
            .map(|block| text_of(&block["text"]))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// What a tool gave back, as a text: its own text, or what its parts say one under the
/// other. A part says its `text`, or its `content`; one that says nothing is left out. (The
/// Python Host's rule for what a card shows of a result.)
fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(_) => clarp_kernel::tools::result_parts(content),
        _ => String::new(),
    }
}

fn update_helper(call: &mut ToolCall, state: &Value, t: i64, out: &mut Vec<Signal>) {
    let cell = clarp_kernel::helper_cells::shown(state, &Default::default());
    if call.cell.as_ref() == Some(&cell) {
        return;
    }
    call.status = match cell["status"].as_str() {
        Some("ok") => ToolStatus::Ok,
        Some("error") => ToolStatus::Error,
        _ => ToolStatus::Running,
    };
    call.ended_at_ms = (call.status != ToolStatus::Running).then_some(t);
    call.cell = Some(cell);
    out.push(Signal::Tool(call.clone()));
}

impl ClaudeInterpreter {
    pub fn new(turn: u64, name: &str) -> Self {
        Self {
            turn,
            name: name.to_string(),
            session: None,
            activity: None,
            draft: None,
            streamed: HashSet::new(),
            replies: 0,
            told: HashMap::new(),
            tools: BTreeMap::new(),
            helpers: BTreeMap::new(),
            background: BTreeMap::new(),
            announced: HashSet::new(),
            usage_limit: false,
            resets_at_ms: None,
            api_error: None,
            result: None,
            stderr: ErrorTail::default(),
            ended: false,
            shown: Shown::default(),
            live_items: HashMap::new(),
            nested_shown: HashMap::new(),
        }
    }

    /// Reports an activity. A tool call is always news; anything else only when it changes.
    fn moved(&mut self, activity: Activity, out: &mut Vec<Signal>) {
        if matches!(activity, Activity::Tool { .. }) || self.activity.as_ref() != Some(&activity) {
            self.activity = Some(activity.clone());
            out.push(Signal::Moved(activity));
        }
    }

    fn reply_id(&self, draft: &Draft) -> String {
        self.row_of(&draft.id)
    }

    /// The id of the reply that the message with this id of the provider's becomes.
    fn row_of(&self, message: &str) -> String {
        // The provider's own name for the message, without its `msg_`: what is left is one
        // unbroken id, as every other id of a conversation is.
        match message.strip_prefix("msg_").unwrap_or(message) {
            "" => format!("r-{}-{}", self.name, self.replies + 1),
            // A reply is written once. More of a message that became one is another.
            name => match self.told.get(message) {
                Some(before) => format!("r-{name}-{}", before + 1),
                None => format!("r-{name}"),
            },
        }
    }

    /// The first text block names the live item. A later reply using an earlier provider id
    /// has a different durable row and must therefore have a different item too.
    fn message_item(&self, draft: &Draft, row: &str) -> Option<String> {
        let (first, _) = draft.blocks.first()?;
        if draft.id.is_empty() || self.told.contains_key(&draft.id) {
            Some(format!("{SHOWN}:reply:{row}"))
        } else {
            Some(format!("{SHOWN}:{}:{first}", draft.id))
        }
    }

    /// The live item and the provisional log row are two views of the same reply.
    fn live(&mut self, out: &mut Vec<Signal>) {
        if let Some(draft) = &self.draft {
            let text = draft.text();
            let row = self.reply_id(draft);
            if let Some(id) = self.message_item(draft, &row) {
                let id = self.live_items.entry(row.clone()).or_insert(id).clone();
                out.push(Signal::Glimpse(Glimpse::Message {
                    id,
                    text: text.clone(),
                    row: Some(row.clone()),
                }));
            }
            if !text.is_empty() {
                out.push(Signal::Live(LiveReply { id: row, text }));
            }
        }
    }

    /// The message being written is whole: it becomes a reply, with what it said and the
    /// tools it calls, and the uses of those tools begin. A message that says nothing and
    /// calls a tool is a reply too: it is the row its tools are shown on.
    fn settle(&mut self, out: &mut Vec<Signal>) {
        let Some(draft) = self.draft.take() else {
            return;
        };
        let text = draft.text();
        if text.trim().is_empty() && draft.tools.is_empty() {
            return;
        }
        let id = self.reply_id(&draft);
        if let Some(item) = self.live_items.remove(&id) {
            out.push(Signal::Glimpse(Glimpse::Done { id: item }));
        }
        self.replies += 1;
        if !draft.id.is_empty() {
            *self.told.entry(draft.id).or_default() += 1;
        }
        out.push(Signal::Reply(Reply {
            origin: clarp_kernel::turn::Origin::User,
            id: id.clone(),
            turn: self.turn,
            text: if text.trim().is_empty() {
                String::new()
            } else {
                text
            },
            trace_id: None,
            tools: draft.tools.clone(),
            backend_session: None,
        }));
        for call in draft.tools {
            if let Some(call) = self.tools.get_mut(&call) {
                call.reply = Some(id.clone());
                out.push(Signal::Tool(call.clone()));
            }
        }
    }

    /// The draft for the message with this id, settling the one before it.
    fn draft_for(&mut self, id: &str, out: &mut Vec<Signal>) -> &mut Draft {
        if self.draft.as_ref().is_some_and(|draft| draft.id != id) {
            self.settle(out);
        }
        self.draft.get_or_insert_with(|| Draft {
            id: id.to_string(),
            blocks: Vec::new(),
            streamed_text: false,
            tools: Vec::new(),
        })
    }

    /// The text block with this index in the message being written.
    fn block(&mut self, index: u64) -> &mut String {
        let draft = self.draft.get_or_insert_with(|| Draft {
            id: String::new(),
            blocks: Vec::new(),
            streamed_text: false,
            tools: Vec::new(),
        });
        draft.streamed_text = true;
        let at = match draft.blocks.iter().position(|(i, _)| *i == index) {
            Some(at) => at,
            None => {
                draft.blocks.push((index, String::new()));
                draft.blocks.len() - 1
            }
        };
        &mut draft.blocks[at].1
    }

    fn on_line(&mut self, line: &str, t: i64, out: &mut Vec<Signal>) {
        // The tool sometimes prints a line that is not an event. It is not ours to read.
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        // Read receipts place user rows in the actor; they carry no tool output.
        if event["type"] == "user" && event["isReplay"] == true {
            return;
        }
        // What a sub-agent says belongs to its own stream. It has no row in the parent's
        // conversation, and its raw block indexes must not replace the parent's.
        let parent = text_of(&event["parent_tool_use_id"]);
        if !parent.is_empty() {
            if event["isMeta"].as_bool() != Some(true) {
                self.nested_shown
                    .entry(parent.to_string())
                    .or_default()
                    .see(&event, Some(&|_| None), out);
            }
            return;
        }
        if event["isMeta"].as_bool() != Some(true) {
            self.shown.see(&event, None, out);
        }
        match text_of(&event["type"]) {
            "system" => self.on_system(&event, out),
            "stream_event" => self.on_stream(&event["event"], out),
            "assistant" => self.on_assistant(&event, t, out),
            "user" => {
                self.on_user(&event["message"], &event["toolUseResult"], t, out);
                let content = &event["message"]["content"];
                if let Some(s) = content.as_str() {
                    self.helper_notifications(s, t, out);
                } else if let Some(parts) = content.as_array() {
                    let texts = parts
                        .iter()
                        .filter(|b| b["type"] == "text")
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>();
                    self.helper_notifications(&texts.join("\n"), t, out);
                }
            }
            "queue-operation" => {
                if let Some(s) = event["content"].as_str() {
                    self.helper_notifications(s, t, out);
                }
            }
            "result" => {
                // One process can answer more than one thing: a session resumed with background
                // work behind it answers that first, with a result of its own. The turn is over
                // when the process is, and the last result is the one that counts.
                self.settle(out);
                // Whatever the provider was asked again for is over with the result.
                if matches!(self.activity, Some(Activity::Retrying(_))) {
                    self.moved(Activity::Thinking, out);
                }
                // What the turn took in is what was sent, what was written to the cache and
                // what was read from it, as the Python Host counts it
                // (`turn_stop._result_detail`): a turn that goes on in a long conversation
                // reads nearly all of it from the cache.
                let said = event["usage"].as_object();
                if let Some(usage) = said.filter(|usage| !usage.is_empty()) {
                    let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
                    out.push(Signal::Usage {
                        tokens_in: count("input_tokens")
                            + count("cache_creation_input_tokens")
                            + count("cache_read_input_tokens"),
                        tokens_out: count("output_tokens"),
                    });
                }
                // What it says its session has cost so far: what the calls would be billed
                // at, also on an account that pays by the month. The running total of the
                // session, carried over where one is continued, and not the turn's own cost:
                // three calls in one session on 17 Nov 2026 said 0.0765, 0.1266 and 0.1436
                // dollars, the second for a turn that took less than the first.
                let cost = event["total_cost_usd"].as_f64();
                if let Some(cost) = cost.filter(|cost| cost.is_finite() && *cost >= 0.0) {
                    out.push(Signal::Cost {
                        micros: (cost * 1_000_000.0).round() as u64,
                    });
                }
                self.result = Some(ResultFacts {
                    is_error: event["is_error"].as_bool().unwrap_or(false),
                    text: text_of(&event["result"]).to_string(),
                    terminal_reason: text_of(&event["terminal_reason"]).to_string(),
                });
                out.push(Signal::Concluded);
                // The answer is whole when it is no error, no account ran out on the way,
                // and nothing of the turn still runs: Claude Code would answer again for it.
                let whole = self.result.as_ref().is_some_and(|result| {
                    !result.is_error && result.terminal_reason != "prompt_too_long"
                }) && !self.usage_limit
                    && self.background.is_empty()
                    && self
                        .tools
                        .values()
                        .all(|call| call.status != ToolStatus::Running);
                if whole {
                    out.push(Signal::Answered);
                }
            }
            "rate_limit_event" => {
                let info = &event["rate_limit_info"];
                let status = text_of(&info["status"]);
                // The account is out when the refusal names the window it ran out of. The
                // turn ends on it, and its end says so: nothing is put into the conversation
                // at this moment. A refusal that names none is the provider's servers holding
                // requests back for a moment, which no other account helps with: Claude Code
                // tries again by itself, and where it gives up its own words say why. Nor is
                // an account out that goes on with usage beyond its window (overage): the tool
                // goes on with it.
                let window = text_of(&info["rateLimitType"]);
                let overage = info["isUsingOverage"].as_bool() == Some(true)
                    || matches!(
                        text_of(&info["overageStatus"]),
                        "allowed" | "allowed_warning"
                    );
                if matches!(status, "rejected" | "blocked") && !window.trim().is_empty() && !overage
                {
                    self.usage_limit = true;
                    self.resets_at_ms = resets_at(info, window);
                }
                // What it says of the account's windows with that is told on.
                if info["unifiedWindows"].is_object() {
                    out.push(Signal::Limits(info.clone()));
                }
            }
            _ => {}
        }
    }

    fn on_system(&mut self, event: &Value, out: &mut Vec<Signal>) {
        match text_of(&event["subtype"]) {
            "init" => {
                let model = text_of(&event["model"]);
                if !model.is_empty() {
                    out.push(Signal::Model(model.to_string()));
                }
                let session = text_of(&event["session_id"]).trim();
                if !session.is_empty() && self.session.as_deref() != Some(session) {
                    self.session = Some(session.to_string());
                    out.push(Signal::Bound {
                        backend_session: session.to_string(),
                    });
                }
            }
            "status" if text_of(&event["status"]) == "compacting" => {
                self.moved(Activity::Compacting, out);
                out.push(Signal::Glimpse(Glimpse::Compacting {
                    prefix: SHOWN.to_string(),
                    over: false,
                }));
            }
            // The provider would not answer (busy, limited, an error of its own), and Claude
            // Code waits to ask it again by itself: the turn says so until its stream goes on.
            // A tool that runs or a compaction says more of what the turn does, and nothing of
            // theirs would end the retry's words.
            "api_retry"
                if !matches!(
                    self.activity,
                    Some(Activity::Tool { .. } | Activity::Compacting)
                ) =>
            {
                let count = |name: &str| {
                    event[name]
                        .as_u64()
                        .and_then(|count| u32::try_from(count).ok())
                };
                self.moved(
                    Activity::Retrying(ProviderRetry {
                        attempt: count("attempt").unwrap_or(1),
                        of: count("max_retries").unwrap_or(0),
                        error: text_of(&event["error"]).to_string(),
                        status: event["error_status"]
                            .as_u64()
                            .and_then(|status| u16::try_from(status).ok()),
                    }),
                    out,
                );
            }
            "compact_boundary" => {
                self.moved(Activity::Thinking, out);
                out.push(Signal::Glimpse(Glimpse::Compacting {
                    prefix: SHOWN.to_string(),
                    over: true,
                }));
                // How much the conversation holds now, where the tool says so: how full it is
                // from here on, until an answer says otherwise.
                if let Some(held) = event["compact_metadata"]["post_tokens"].as_u64() {
                    out.push(Signal::Context { tokens: held });
                }
                if let Some(record) = clarp_kernel::compaction::boundary(event) {
                    out.push(Signal::Compacted(record));
                }
            }
            _ => {}
        }
    }

    /// A piece of a message, as the provider streams it.
    fn on_stream(&mut self, piece: &Value, out: &mut Vec<Signal>) {
        let index = piece["index"].as_u64().unwrap_or(0);
        match text_of(&piece["type"]) {
            "message_start" => {
                // The provider answers: whatever it was retried for is over.
                if matches!(self.activity, Some(Activity::Retrying(_))) {
                    self.moved(Activity::Thinking, out);
                }
                let id = text_of(&piece["message"]["id"]).to_string();
                if id.is_empty() {
                    // A message start is a new boundary even when neither message has an id.
                    self.settle(out);
                } else {
                    self.streamed.insert(id.clone());
                }
                self.draft_for(&id, out);
            }
            "content_block_start" => {
                let block = &piece["content_block"];
                match text_of(&block["type"]) {
                    "text" => {
                        self.moved(Activity::Responding, out);
                        let text = text_of(&block["text"]);
                        self.block(index).push_str(text);
                        self.live(out);
                    }
                    "thinking" | "redacted_thinking" => self.moved(Activity::Thinking, out),
                    "tool_use" | "server_tool_use" => {
                        self.announce(text_of(&block["id"]), text_of(&block["name"]), out);
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let delta = &piece["delta"];
                match text_of(&delta["type"]) {
                    "text_delta" => {
                        let text = text_of(&delta["text"]);
                        if !text.is_empty() {
                            self.moved(Activity::Responding, out);
                            self.block(index).push_str(text);
                            self.live(out);
                        }
                    }
                    "thinking_delta" | "signature_delta" => self.moved(Activity::Thinking, out),
                    _ => {}
                }
            }
            "message_stop" => self.settle(out),
            _ => {}
        }
    }

    /// Reports a tool call as the agent's activity, once.
    fn announce(&mut self, id: &str, name: &str, out: &mut Vec<Signal>) {
        if !id.is_empty() && self.announced.insert(id.to_string()) {
            let name = if name.is_empty() { "tool" } else { name };
            self.moved(
                Activity::Tool {
                    name: name.to_string(),
                },
                out,
            );
        }
    }

    /// A whole message, or a whole block of one: where the tool calls are complete.
    fn on_assistant(&mut self, event: &Value, t: i64, out: &mut Vec<Signal>) {
        let message = &event["message"];
        let id = text_of(&message["id"]).to_string();
        let Some(content) = message["content"].as_array() else {
            return;
        };
        // A message, the agent's or the tool's own about the provider: the retries are over,
        // answered or given up.
        if matches!(self.activity, Some(Activity::Retrying(_))) {
            self.moved(Activity::Thinking, out);
        }
        // When the provider cannot be reached or refuses, Claude Code writes the error where a
        // message of the agent would be. The agent did not say it: it is why the turn failed.
        let marked = |value: &Value| value["isApiErrorMessage"].as_bool() == Some(true);
        if marked(event) || marked(message) || text_of(&message["model"]) == "<synthetic>" {
            let said = content_text(&Value::Array(content.clone()));
            if !said.trim().is_empty() {
                self.api_error = Some(said);
            }
            return;
        }
        // How full the conversation is: what this answer was made from, sent anew, read from
        // the cache and written to it. The sum a turn's result says counts every step of the
        // turn anew, and says nothing of that (the Python Host reads the same off the
        // transcript's last answer, `claude_transcript.context_tokens_from_jsonl`).
        let said = message["usage"].as_object();
        if let Some(usage) = said.filter(|usage| !usage.is_empty()) {
            let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
            out.push(Signal::Context {
                tokens: count("input_tokens")
                    + count("cache_read_input_tokens")
                    + count("cache_creation_input_tokens"),
            });
        }
        let streamed = if id.is_empty() {
            self.draft
                .as_ref()
                .is_some_and(|draft| draft.id.is_empty() && draft.streamed_text)
        } else {
            self.streamed.contains(&id)
        };
        for block in content {
            match text_of(&block["type"]) {
                "tool_use" | "server_tool_use" => {
                    let call_id = text_of(&block["id"]);
                    if call_id.is_empty() {
                        continue;
                    }
                    let name = match text_of(&block["name"]) {
                        "" => "tool",
                        name => name,
                    };
                    self.announce(call_id, name, out);
                    if !self.tools.contains_key(call_id) {
                        // The call belongs to its message, and is told when that message
                        // is whole: after the reply it is shown on.
                        self.draft_for(&id, out).tools.push(call_id.to_string());
                        let cell = if clarp_kernel::helper_cells::is_helper(name)
                            && block["type"] == "tool_use"
                        {
                            let state =
                                clarp_kernel::helper_cells::started(call_id, &block["input"]);
                            let cell =
                                clarp_kernel::helper_cells::shown(&state, &Default::default());
                            self.helpers.insert(call_id.to_owned(), state);
                            Some(cell)
                        } else {
                            None
                        };
                        let call = ToolCall {
                            cell,
                            origin: clarp_kernel::turn::Origin::User,
                            id: call_id.to_string(),
                            turn: self.turn,
                            name: name.to_string(),
                            input: block["input"].clone(),
                            status: ToolStatus::Running,
                            output: None,
                            started_at_ms: t,
                            ended_at_ms: None,
                            ..ToolCall::default()
                        };
                        self.tools.insert(call_id.to_string(), call);
                    }
                }
                "text" if !streamed => {
                    let text = text_of(&block["text"]);
                    if text.is_empty() {
                        continue;
                    }
                    // A message that arrives whole was not seen being written: the agent is
                    // said to be answering only while its answer streams, as the Python Host
                    // says it.
                    let draft = self.draft_for(&id, out);
                    let index = draft.blocks.len() as u64;
                    draft.blocks.push((index, text.to_string()));
                    self.live(out);
                }
                _ => {}
            }
        }
        // A complete Agent/Task block can run for minutes before another
        // parent message arrives. Publish its row as soon as the call is known.
        if self
            .draft
            .as_ref()
            .is_some_and(|d| d.tools.iter().any(|id| self.helpers.contains_key(id)))
        {
            self.settle(out);
        }
    }

    /// What came back to the agent: the results of its tool calls.
    fn on_user(&mut self, message: &Value, meta: &Value, t: i64, out: &mut Vec<Signal>) {
        let Some(content) = message["content"].as_array() else {
            return;
        };
        // A result of a call the message being written makes: that message is whole enough.
        let answered = |draft: &Draft| {
            content.iter().any(|block| {
                text_of(&block["type"]) == "tool_result"
                    && draft
                        .tools
                        .iter()
                        .any(|call| call == text_of(&block["tool_use_id"]))
            })
        };
        if self.draft.as_ref().is_some_and(answered) {
            self.settle(out);
        }
        let mut finished = false;
        for block in content {
            if text_of(&block["type"]) != "tool_result" {
                continue;
            }
            let Some(call) = self.tools.get_mut(text_of(&block["tool_use_id"])) else {
                continue;
            };
            // A call that started work in the background returns at once, with the task's id.
            if let Some(task) = meta["backgroundTaskId"]
                .as_str()
                .filter(|id| !id.is_empty())
            {
                self.background.insert(call.id.clone(), task.to_string());
            }
            if let Some(state) = self.helpers.get_mut(&call.id) {
                clarp_kernel::helper_cells::returned(state, block, meta);
                update_helper(call, state, t, out);
                finished |= call.status != ToolStatus::Running;
                continue;
            }
            if call.status != ToolStatus::Running {
                continue;
            }
            call.status = if block["is_error"].as_bool().unwrap_or(false) {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            };
            call.output = Some(shorten(&result_text(&block["content"]), MAX_TOOL_OUTPUT));
            call.ended_at_ms = Some(t);
            out.push(Signal::Tool(call.clone()));
            finished = true;
        }
        if finished {
            self.moved(Activity::Thinking, out);
        }
    }

    fn helper_notifications(&mut self, text: &str, t: i64, out: &mut Vec<Signal>) {
        if !text.contains("<task-notification>") {
            return;
        }
        clarp_kernel::helper_cells::notifications(text, |id, status, agent, result| {
            // Background work whose end is told is over, named by its call or its task.
            self.background
                .retain(|call, task| call != id && (agent.is_empty() || task != agent));
            if let Some(state) = self.helpers.get_mut(id)
                && let Some(call) = self.tools.get_mut(id)
            {
                clarp_kernel::helper_cells::notified(state, status, agent, result);
                update_helper(call, state, t, out);
            }
        });
    }

    fn on_exit(&mut self, code: Option<i32>, signal: Option<i32>, out: &mut Vec<Signal>) {
        if self.ended {
            return;
        }
        self.ended = true;
        // A tool that still runs when the process goes is left as it is: what becomes of
        // it follows from how the turn ended, which is the Host's to say.
        self.settle(out);
        // What Claude Code said went wrong comes first; what else is known comes after it.
        let api_error = self.api_error.take();
        let failed = |detail: String| RunOutcome::Failed {
            reason: match &api_error {
                Some(said) if !detail.contains(said.as_str()) => {
                    shorten(&format!("{said}\n{detail}"), 900)
                }
                _ => detail,
            },
        };
        let completed = signal.is_none()
            && code == Some(0)
            && self.result.as_ref().is_some_and(|result| !result.is_error);
        // A turn that completed did so, whatever was said of the account on the way.
        let outcome = if self.usage_limit && !completed {
            // In the tool's own words, which say which window and when; read as a usage
            // limit, as the refusal said it is. A result that is no error is the agent's
            // answer, not the tool's words on the refusal.
            let said = api_error
                .clone()
                .or_else(|| {
                    let failed = self.result.as_ref().filter(|result| result.is_error);
                    failed.map(|result| result.text.clone())
                })
                .map(|said| shorten(said.trim(), 600))
                .unwrap_or_default();
            let limit = |reason: &str| failures::classify_error(reason) == failures::USAGE_LIMIT;
            let prefixed = format!("{USAGE_LIMIT}: {said}");
            let reason = if said.is_empty() {
                USAGE_LIMIT.to_string()
            } else if limit(&said) {
                said
            } else if limit(&prefixed) {
                prefixed
            } else {
                // Words that read as another failure before they read as a limit would make
                // the turn that: the refusal alone is said.
                USAGE_LIMIT.to_string()
            };
            if let Some(at_ms) = self.resets_at_ms {
                out.push(Signal::OutUntil { at_ms });
            }
            RunOutcome::Failed { reason }
        } else if let Some(signal) = signal {
            RunOutcome::Interrupted {
                reason: format!("claude was ended by signal {signal}"),
            }
        } else if let Some(result) = self
            .result
            .as_ref()
            .filter(|result| result.terminal_reason == "prompt_too_long")
        {
            // The conversation no longer fits the model. The tool exits badly on it, which
            // says nothing more: its own words say how much too long it is.
            let said = match result.text.trim() {
                "" => api_error.as_deref().unwrap_or_default(),
                said => said,
            };
            RunOutcome::Failed {
                reason: failures::prompt_too_long(&shorten(said, 600)),
            }
        } else if code != Some(0) {
            failed(
                self.stderr
                    .text()
                    .unwrap_or_else(|| format!("claude exited with code {}", code.unwrap_or(-1))),
            )
        } else {
            match &self.result {
                None => failed(
                    self.stderr
                        .text()
                        .unwrap_or_else(|| "claude ended without a result".to_string()),
                ),
                Some(result) if result.is_error => failed(if result.text.trim().is_empty() {
                    "claude reported an error".to_string()
                } else {
                    shorten(&result.text, 600)
                }),
                Some(_) => RunOutcome::Completed,
            }
        };
        out.push(Signal::Ended(outcome));
    }
}

impl Interpreter for ClaudeInterpreter {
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
