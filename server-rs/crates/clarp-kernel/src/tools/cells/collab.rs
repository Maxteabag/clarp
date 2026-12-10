//! Tool cell rendering for Codex subagents and collaborative tool events.

use super::*;

// ---- the agents Codex starts itself --------------------------------------------------------

/// A status as a word and what it says, in each way Codex writes one: a name, or a name
/// with a message (`_status_text`).
fn status_text(status: Option<&Value>) -> (String, String) {
    match status {
        Some(Value::Object(fields)) if !fields.is_empty() => {
            let Some((name, message)) = fields.iter().next() else {
                return ("Recorded".to_string(), String::new());
            };
            let word = capitalized(&name.replace('_', " "));
            match message
                .as_str()
                .filter(|message| !python::strip(message).is_empty())
            {
                Some(message) => (word, clip(&one_line(message), 240)),
                None => (word, String::new()),
            }
        }
        Some(Value::String(_)) => (capitalized(&token(status).replace('_', " ")), String::new()),
        _ => ("Recorded".to_string(), String::new()),
    }
}

/// What a status makes of a cell: `error`, `running`, `ok` or `recorded` (`_status_cell_state`).
fn status_state(status: Option<&Value>, call_status: Option<&Value>) -> &'static str {
    let key = match status {
        Some(Value::Object(fields)) => fields
            .keys()
            .next()
            .map(|name| token_of(name))
            .unwrap_or_default(),
        Some(Value::String(_)) => token(status),
        _ => String::new(),
    };
    let call = token(call_status);
    if matches!(key.as_str(), "errored" | "error" | "failed" | "not_found") || call == "failed" {
        "error"
    } else if matches!(key.as_str(), "running" | "pending_init")
        || matches!(call.as_str(), "in_progress" | "running")
    {
        "running"
    } else if matches!(key.as_str(), "completed" | "shutdown" | "interrupted")
        || call == "completed"
    {
        "ok"
    } else {
        "recorded"
    }
}

/// How an agent is named: by its nickname and its role, or by the start of its thread
/// (`_agent_label`).
fn agent_label(thread: Option<&Value>, nickname: Option<&Value>, role: Option<&Value>) -> String {
    let nickname = text_of(&[nickname]);
    let role = text_of(&[role]);
    let (nickname, role) = (python::strip(&nickname), python::strip(&role));
    match (nickname.is_empty(), role.is_empty()) {
        (false, false) => format!("{nickname} [{role}]"),
        (false, true) => nickname.to_string(),
        (true, false) => format!("[{role}]"),
        (true, true) => {
            let thread = text_of(&[thread]);
            let thread = python::strip(&thread);
            if thread.is_empty() {
                "Agent".to_string()
            } else {
                head(thread, 8)
            }
        }
    }
}

/// A line for each agent of a map of threads to their states (`_agent_state_lines`).
fn agent_state_lines(states: Option<&Value>) -> Vec<Value> {
    let Some(states) = states.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut threads: Vec<(&String, &Value)> = states.iter().collect();
    threads.sort_by(|left, right| left.0.cmp(right.0));
    let mut lines = Vec::new();
    for (thread, state) in threads {
        let alone;
        let state = match state.as_object() {
            Some(state) => state,
            None => {
                alone = Map::from_iter([("status".to_string(), state.clone())]);
                &alone
            }
        };
        let (word, mut message) = status_text(field(state, &["status"]));
        let own = field(state, &["message"]).and_then(Value::as_str);
        if let Some(own) = own.filter(|own| message.is_empty() && !python::strip(own).is_empty()) {
            message = clip(&one_line(own), 240);
        }
        let label = agent_label(
            Some(&Value::from(thread.as_str())),
            field(state, &["agent_nickname", "agentNickname", "nickname"]),
            field(
                state,
                &["agent_role", "agentRole", "agent_type", "agentType", "role"],
            ),
        );
        let text = if message.is_empty() {
            word
        } else {
            format!("{word} - {message}")
        };
        lines.push(line(&text, &label, "status"));
    }
    lines
}

fn counted_agents(count: usize) -> String {
    match count {
        0 => "agents".to_string(),
        1 => "1 agent".to_string(),
        count => format!("{count} agents"),
    }
}

/// The cell of a call that starts, waits for, writes to, resumes or closes an agent, by the
/// name of the call (`_subagent_tool_cell`). `None`: the call is none of those.
pub fn subagent_call(name: &str, payload: &Map<String, Value>, running: bool) -> Option<Value> {
    let given = object_of(payload.get("arguments"));
    let id = text_of(&[payload.get("call_id"), payload.get("id")]);
    let status = if running { "running" } else { "recorded" };
    if name == "spawn_agent" {
        let role = text_of(&[given.get("agent_type"), given.get("agent_role")]);
        let role = python::strip(&role);
        let task = text_of(&[given.get("message"), given.get("prompt")]);
        let task = python::strip(&task);
        let mut lines = Vec::new();
        if !task.is_empty() {
            lines.push(detail(&clip(&one_line(task), 240), "Task"));
        }
        let title = if running {
            "Spawning agent"
        } else {
            "Spawned agent"
        };
        let summary = if role.is_empty() { "agent" } else { role };
        return Some(cell("subagents", title, summary, status, &id, lines));
    }
    // `wait_agent` waits for agents. The outer `wait` takes up a command that was left
    // running, and names no agent.
    let waits = name == "wait" && (given.contains_key("target") || given.contains_key("targets"));
    if name == "wait_agent" || waits {
        let targets = listed(some_of(&[given.get("targets"), given.get("target")]));
        let lines = targets
            .iter()
            .map(|target| line(&head(&said(target), 36), "Agent", "muted"));
        let title = if running {
            "Waiting for agents"
        } else {
            "Finished waiting"
        };
        let summary = counted_agents(targets.len());
        return Some(cell(
            "subagents",
            title,
            &summary,
            status,
            &id,
            lines.collect(),
        ));
    }
    let action = match name {
        "send_input" => "Sent input to agent",
        "resume_agent" => "Resumed agent",
        "close_agent" => "Closed agent",
        _ => return None,
    };
    let target = some_of(&[given.get("target"), given.get("id")]);
    let task = text_of(&[given.get("message")]);
    let task = python::strip(&task);
    let mut lines = Vec::new();
    if let Some(target) = target {
        lines.push(line(&head(&said(target), 36), "Agent", "muted"));
    }
    if !task.is_empty() {
        lines.push(detail(&clip(&one_line(task), 240), "Input"));
    }
    let summary = target.map_or("agent".to_string(), |target| head(&said(target), 8));
    Some(cell("subagents", action, &summary, status, &id, lines))
}

/// The cell of such a call with what came back for it (`_subagent_output_cell`).
pub(super) fn subagent_answered(held: &Value, output: &Value) -> Value {
    let title = text_of(&[held.get("title")]);
    let data = object_of(Some(output));
    let mut cell = held.clone();
    let mut lines = match held.get("lines") {
        Some(Value::Array(lines)) => lines.clone(),
        _ => Vec::new(),
    };
    if data.contains_key("agent_id") || data.contains_key("nickname") {
        let role = any_of(&[data.get("agent_role"), data.get("agent_type")]);
        let label = agent_label(data.get("agent_id"), data.get("nickname"), role);
        cell["title"] = Value::from("Spawned agent");
        cell["summary"] = Value::from(label);
        cell["status"] = Value::from("ok");
        if let Some(thread) = data.get("agent_id").filter(|thread| python::truthy(thread)) {
            lines.push(line(&said(thread), "Thread", "muted"));
        }
    } else if data.contains_key("status") {
        let (word, message) = status_text(data.get("status"));
        cell["status"] = Value::from(status_state(data.get("status"), None));
        if title.contains("Waiting") {
            cell["title"] = Value::from("Finished waiting");
        }
        let text = if message.is_empty() {
            word
        } else {
            format!("{word} - {message}")
        };
        lines.push(line(&text, "Status", "status"));
    } else if let Some(result) = data.get("completed") {
        cell["status"] = Value::from("ok");
        lines.push(line(&clip(&said(result), 240), "Result", "status"));
    } else {
        cell["status"] = Value::from("ok");
        if let Some(text) = output
            .as_str()
            .filter(|text| !python::strip(text).is_empty())
        {
            lines.push(line(&clip(&one_line(text), 240), "Result", "status"));
        }
    }
    cell["lines"] = Value::Array(lines);
    cell
}

/// The cell of an item that is such a call (`_collab_tool_cell`). `None`: the item is none.
pub fn collab_item(item: &Map<String, Value>, running: bool) -> Option<Value> {
    let details = item
        .get("details")
        .and_then(Value::as_object)
        .unwrap_or(item);
    let kind = token(any_of(&[details.get("type"), item.get("type")]));
    if !matches!(kind.as_str(), "collab_tool_call" | "collab_agent_tool_call") {
        return None;
    }
    let tool = token(field(details, &["tool"]));
    let receivers = listed(some_of(&[field(
        details,
        &["receiver_thread_ids", "receiverThreadIds"],
    )]));
    let first = receivers.first().filter(|first| python::truthy(first));
    let status = if running {
        "running"
    } else {
        status_state(None, field(details, &["status"]))
    };
    let prompt = text_of(&[field(details, &["prompt"])]);
    let prompt = python::strip(&prompt);
    let title = match (tool.as_str(), running) {
        ("spawn_agent", true) => "Spawning agent",
        ("spawn_agent", false) => "Spawned agent",
        ("send_input", true) => "Sending input to agent",
        ("send_input", false) => "Sent input to agent",
        ("wait", true) => "Waiting for agents",
        ("wait", false) => "Finished waiting",
        ("resume_agent", true) => "Resuming agent",
        ("resume_agent", false) => "Resumed agent",
        ("close_agent", true) => "Closing agent",
        ("close_agent", false) => "Closed agent",
        _ => "Agent activity",
    };
    let mut lines = Vec::new();
    if !prompt.is_empty() {
        lines.push(detail(&clip(&one_line(prompt), 240), "Task"));
    }
    lines.extend(agent_state_lines(field(
        details,
        &["agents_states", "agentsStates"],
    )));
    if let Some(first) = first.filter(|_| lines.is_empty()) {
        lines.push(line(&said(first), "Agent", "muted"));
    }
    let summary = match first {
        _ if tool == "wait" && receivers.len() > 1 => format!("{} agents", receivers.len()),
        Some(first) => head(&said(first), 8),
        None => String::new(),
    };
    let id = text_of(&[
        field(item, &["id"]),
        field(details, &["id", "call_id", "callId"]),
    ]);
    Some(cell("subagents", title, &summary, status, &id, lines))
}

/// The cell of an event Codex writes of an agent it started (`_collab_protocol_cell`).
/// `None`: the event is none of those.
pub fn collab_event(event: &str, payload: &Map<String, Value>) -> Option<Value> {
    let id = text_of(&[payload.get("call_id")]);
    let begins = event.ends_with("_begin");
    let ended = |status: Option<&Value>| {
        if begins {
            "running"
        } else {
            status_state(status, None)
        }
    };
    let of = |name: &str| payload.get(name);
    let prompt = text_of(&[of("prompt")]);
    let prompt = clip(&one_line(python::strip(&prompt)), 240);
    match event {
        "collab_agent_spawn_begin" | "collab_agent_spawn_end" => {
            let thread = of("new_thread_id").filter(|thread| python::truthy(thread));
            let role = any_of(&[of("new_agent_role"), of("agent_type")]);
            let mut lines = Vec::new();
            if !prompt.is_empty() {
                lines.push(detail(&prompt, "Task"));
            }
            if let Some(thread) = thread {
                lines.push(line(&said(thread), "Thread", "muted"));
            }
            let title = if begins {
                "Spawning agent"
            } else {
                "Spawned agent"
            };
            let summary = agent_label(of("new_thread_id"), of("new_agent_nickname"), role);
            Some(cell(
                "subagents",
                title,
                &summary,
                ended(of("status")),
                &id,
                lines,
            ))
        }
        "collab_agent_interaction_begin" | "collab_agent_interaction_end" => {
            let role = any_of(&[of("receiver_agent_role"), of("agent_type")]);
            let mut lines = Vec::new();
            if !prompt.is_empty() {
                lines.push(detail(&prompt, "Input"));
            }
            let title = if begins {
                "Sending input to agent"
            } else {
                "Sent input to agent"
            };
            let summary = agent_label(
                of("receiver_thread_id"),
                of("receiver_agent_nickname"),
                role,
            );
            Some(cell(
                "subagents",
                title,
                &summary,
                ended(of("status")),
                &id,
                lines,
            ))
        }
        "collab_waiting_begin" | "collab_waiting_end" => {
            let receivers = listed(some_of(&[of("receiver_thread_ids")]));
            let mut lines = Vec::new();
            let status = if begins {
                let known = of("receiver_agents").and_then(Value::as_array);
                for (at, thread) in receivers.iter().enumerate() {
                    let nothing = Map::new();
                    let meta = known
                        .and_then(|known| known.get(at))
                        .and_then(Value::as_object);
                    let meta = meta.unwrap_or(&nothing);
                    let nickname = any_of(&[meta.get("agent_nickname"), meta.get("agentNickname")]);
                    let role = any_of(&[
                        meta.get("agent_role"),
                        meta.get("agentRole"),
                        meta.get("agent_type"),
                    ]);
                    let label = agent_label(Some(thread), nickname, role);
                    lines.push(line(&said(thread), &label, "muted"));
                }
                "running"
            } else {
                let listed = any_of(&[of("agent_statuses"), of("agentStatuses")]);
                match listed
                    .and_then(Value::as_array)
                    .filter(|listed| !listed.is_empty())
                {
                    Some(listed) => {
                        for entry in listed.iter().filter_map(object) {
                            let thread = any_of(&[entry.get("thread_id"), entry.get("threadId")]);
                            let (word, message) = status_text(entry.get("status"));
                            let text = if message.is_empty() {
                                word
                            } else {
                                format!("{word} - {message}")
                            };
                            let nickname =
                                any_of(&[entry.get("agent_nickname"), entry.get("agentNickname")]);
                            let role = any_of(&[
                                entry.get("agent_role"),
                                entry.get("agentRole"),
                                entry.get("agent_type"),
                            ]);
                            lines.push(line(&text, &agent_label(thread, nickname, role), "status"));
                        }
                    }
                    None => {
                        if let Some(Value::Object(statuses)) = any_of(&[of("statuses")]) {
                            let each = statuses.iter().map(|(thread, state)| {
                                (thread.clone(), json!({ "status": state }))
                            });
                            let states = Value::Object(each.collect());
                            lines.extend(agent_state_lines(Some(&states)));
                        }
                    }
                }
                let failed = lines.iter().any(|line| {
                    let text = text_of(&[line.get("text")]).to_lowercase();
                    ["errored", "not found", "error"]
                        .iter()
                        .any(|start| text.starts_with(start))
                });
                if failed { "error" } else { "ok" }
            };
            let count = if receivers.is_empty() {
                lines.len()
            } else {
                receivers.len()
            };
            let title = if begins {
                "Waiting for agents"
            } else {
                "Finished waiting"
            };
            Some(cell(
                "subagents",
                title,
                &counted_agents(count),
                status,
                &id,
                lines,
            ))
        }
        "collab_close_begin" | "collab_close_end" | "collab_resume_begin" | "collab_resume_end" => {
            let thread = of("receiver_thread_id").filter(|thread| python::truthy(thread));
            let role = any_of(&[of("receiver_agent_role"), of("agent_type")]);
            let title = match (event.starts_with("collab_close"), begins) {
                (true, true) => "Closing agent",
                (true, false) => "Closed agent",
                (false, true) => "Resuming agent",
                (false, false) => "Resumed agent",
            };
            let lines = thread.map(|thread| line(&said(thread), "Thread", "muted"));
            let summary = agent_label(
                of("receiver_thread_id"),
                of("receiver_agent_nickname"),
                role,
            );
            Some(cell(
                "subagents",
                title,
                &summary,
                ended(of("status")),
                &id,
                lines.into_iter().collect(),
            ))
        }
        "sub_agent_activity" => {
            let kind = token(of("kind"));
            let path = text_of(&[of("agent_path"), of("agentPath")]);
            let title = match kind.as_str() {
                "started" => "Started subagent",
                "interacted" => "Interacted with subagent",
                "interrupted" => "Interrupted subagent",
                _ => "Subagent activity",
            };
            let status = if kind == "interrupted" { "error" } else { "ok" };
            let own = text_of(&[of("event_id"), of("eventId")]);
            let id = if own.is_empty() { id } else { own };
            Some(cell(
                "subagents",
                title,
                python::strip(&path),
                status,
                &id,
                Vec::new(),
            ))
        }
        _ => None,
    }
}

