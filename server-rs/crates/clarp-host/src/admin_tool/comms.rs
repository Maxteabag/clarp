//! `clarp-admin call`, `oracle`, and `schedule` commands.

use clarp_backend::SESSION_ENV;
use clarp_kernel::calls::{ADMINISTRATOR, Refused};
use clarp_kernel::python;
use serde_json::{Value, json};

use super::{shown, utc, written_from};
use crate::agent::Unavailable;
use crate::artifact_tool::parse;
use crate::edge::App;
use crate::tools::{ToolAnswer, ToolCall};

/// What a ring held as a live voice call is about, as a file has it: no larger than such a
/// context may be, in UTF-8, and JSON. `Err`: why it cannot be used, in words.
fn event_context(file: &std::path::Path) -> Result<Value, String> {
    use std::io::Read;
    let most = clarp_kernel::live_call::CONTEXT_BYTES;
    let opened = std::fs::File::open(file).map_err(|error| error.to_string())?;
    let mut raw = Vec::new();
    // One byte more than it may be, so that one too large is seen to be.
    let read = opened.take(most as u64 + 1).read_to_end(&mut raw);
    read.map_err(|error| error.to_string())?;
    if raw.len() > most {
        return Err(format!("over {most} bytes"));
    }
    let text = String::from_utf8(raw).map_err(|error| error.to_string())?;
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

/// `clarp-admin call status|start|end|add|remove|hold|resume|switch|transfer`: an agent
/// manages its user's call (the skill `clarp-calls`): who is in it, on hold, or has the
/// floor. The answer is printed as the Python tool prints it: the Host's answer as JSON, and
/// exit 1 when the Host refuses. The agent that asks is the one whose turn this is.
pub(super) async fn call(app: &App, tool: &ToolCall, args: &[String]) -> ToolAnswer {
    use clarp_kernel::calls::{ADMINISTRATOR, Asker};
    let usage = |why: &str| {
        let commands = "{status,start,end,add,remove,hold,resume,switch,transfer,ring,ring-status,\
                        ring-cancel,rings}";
        ToolAnswer::said(
            2,
            format!("usage: clarp-admin call [-h] {commands} ...\nclarp-admin call: error: {why}"),
        )
    };
    let Some((command, rest)) = args.split_first() else {
        return usage("the following arguments are required: call_command");
    };
    // What stands for itself after the command: no agent, one, or one and more.
    const MANY: [&str; 17] = [
        "AGENT", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]",
        "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]", "[AGENT]",
        "[AGENT]",
    ];
    let names: &[&str] = match command.as_str() {
        "status" | "end" => &[],
        "start" => &MANY,
        "add" | "remove" | "hold" | "resume" | "switch" | "transfer" => &MANY[..1],
        "ring" | "ring-status" | "ring-cancel" | "rings" => {
            return ring(app, tool, command, rest).await;
        }
        other => {
            let said = python::text(other);
            return usage(&format!("argument call_command: invalid choice: {said}"));
        }
    };
    let parsed = match parse(rest, &["--call", "--principal"], &[], names) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let agents = &parsed.positional;
    let by = tool
        .env
        .get(SESSION_ENV)
        .map_or("", |session| session.trim());
    let by = app
        .member(by)
        .map_or_else(String::new, |member| member.record.session.clone());
    let (call_id, principal) = (
        parsed.option("--call").unwrap_or("").to_string(),
        parsed.option("--principal").unwrap_or("").to_string(),
    );
    let asker = Asker {
        caller: ADMINISTRATOR,
        call_id: &call_id,
        principal: &principal,
        by: &by,
    };
    let desk = app.calls.clone();
    let asked = desk.ask_public(app, |calls, at, (roster, new_id), out| {
        match command.as_str() {
            "status" => calls.snapshot(asker, at, out),
            "start" => {
                let asker = Asker {
                    call_id: "",
                    ..asker
                };
                calls.start(asker, (agents, "", None), (roster, new_id), at, out)
            }
            "end" => calls.end(asker, at, out),
            action => calls.change(asker, (action, &agents[0]), roster, at, out),
        }
    });
    match asked.await {
        Ok(Ok(answer)) => shown(&answer),
        Ok(Err(refused)) => match serde_json::to_string_pretty(&refused.body) {
            Ok(body) => ToolAnswer::printed(1, body),
            Err(error) => ToolAnswer::said(1, format!("clarp-admin: {error}")),
        },
        Err(unavailable) => ToolAnswer::said(1, format!("clarp-admin call: {}", unavailable.0)),
    }
}

/// `clarp-admin oracle connect AGENT [--principal PRINCIPAL]`: an agent puts the user's call
/// of the Oracle through to an agent, or back to the Oracle (`docs/oracle-handoff.md`). It is
/// answered once the phone has settled the handoff, and printed as the Python tool prints
/// it: the Host's answer as JSON, and exit 1 where the Host refuses.
pub(super) async fn oracle(app: &App, args: &[String]) -> ToolAnswer {
    let usage = |of: &str, line: &str, why: &str| {
        let said = format!("usage: clarp-admin {of} [-h] {line}\nclarp-admin {of}: error: {why}");
        ToolAnswer::said(2, said)
    };
    let Some((command, rest)) = args.split_first() else {
        let why = "the following arguments are required: oracle_command";
        return usage("oracle", "{connect} ...", why);
    };
    if command != "connect" {
        let said = python::text(command);
        let why =
            format!("argument oracle_command: invalid choice: {said} (choose from 'connect')");
        return usage("oracle", "{connect} ...", &why);
    }
    let parsed = match parse(rest, &["--principal"], &[], &["agent"]) {
        Ok(parsed) => parsed,
        Err(why) => return usage("oracle connect", "[--principal PRINCIPAL] agent", &why),
    };
    let agent = json!(parsed.positional[0]);
    let phone = json!(parsed.option("--principal").unwrap_or(""));
    let administrator = clarp_kernel::oracle::handoffs::ADMINISTRATOR;
    match crate::oracle::put_through(app, administrator, &agent, &phone).await {
        Ok(Ok(answer)) => shown(&answer),
        Ok(Err(refused)) => match serde_json::to_string_pretty(&refused.body()) {
            Ok(body) => ToolAnswer::printed(1, body),
            Err(error) => ToolAnswer::said(1, format!("clarp-admin: {error}")),
        },
        Err(error) => ToolAnswer::said(1, format!("clarp-admin oracle: {}", error.message())),
    }
}

/// What the Host answered a request about a ring, as the Python tool prints it: the answer
/// or the refusal as JSON, and exit 1 for a refusal.
fn ring_said(asked: Result<Result<Value, Refused>, Unavailable>) -> ToolAnswer {
    match asked {
        Ok(Ok(answer)) => shown(&answer),
        Ok(Err(refused)) => match serde_json::to_string_pretty(&refused.body) {
            Ok(body) => ToolAnswer::printed(1, body),
            Err(error) => ToolAnswer::said(1, format!("clarp-admin: {error}")),
        },
        Err(unavailable) => ToolAnswer::said(1, format!("clarp-admin call: {}", unavailable.0)),
    }
}

/// How often a tool that waits for its ring asks how it stands, and how long at most.
const RING_ASKED_EVERY_MS: u64 = 2_000;
const RING_WAITED_MS: i64 = 90_000;

/// `clarp-admin call ring --reason WHY --say LINE [--agent A] [--wait]`: an agent calls its
/// owner (the skill `clarp-calls`, `docs/agent-rings.md`): the phone rings with the reason,
/// and when the user answers, the line is heard first, in the agent's own voice. The agent
/// whose turn this is rings as itself; outside a turn, `--agent` names who rings. With
/// `--wait` the tool answers when the call was answered, declined or missed.
/// `ring-status [RING_ID]` reads a ring, `ring-cancel RING_ID` takes one back, and
/// `rings on|off|status` is the owner's switch. Printed as the Python tool prints it.
async fn ring(app: &App, tool: &ToolCall, command: &str, rest: &[String]) -> ToolAnswer {
    let usage = |line: &str, why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin call {command} [-h] {line}\nclarp-admin call {command}: error: {why}"
            ),
        )
    };
    // The agent whose turn this is: it rings, and takes back, as itself only.
    let own = tool
        .env
        .get(SESSION_ENV)
        .map_or("", |session| session.trim());
    let own = app
        .member(own)
        .map_or_else(String::new, |member| member.record.agent_id.clone());
    let desk = app.calls.clone();
    match command {
        "ring" => {
            let line = "--reason REASON --say SAY [--agent AGENT] [--wait] [--oracle] \
                        [--context-file CONTEXT_FILE] [--listen-first]";
            let valued = ["--reason", "--say", "--agent", "--context-file"];
            let flags = ["--wait", "--oracle", "--listen-first"];
            let parsed = match parse(rest, &valued, &flags, &[]) {
                Ok(parsed) => parsed,
                Err(why) => return usage(line, &why),
            };
            let missing: Vec<&str> = ["--reason", "--say"]
                .into_iter()
                .filter(|name| parsed.option(name).is_none())
                .collect();
            if !missing.is_empty() {
                let why = format!(
                    "the following arguments are required: {}",
                    missing.join(", ")
                );
                return usage(line, &why);
            }
            let (live, context) = (
                parsed.flags.contains("--oracle"),
                parsed
                    .option("--context-file")
                    .is_some_and(|file| !file.is_empty()),
            );
            if context && !live {
                return ToolAnswer::said(2, "clarp-admin call ring: --context-file needs --oracle");
            }
            if live && !context {
                return ToolAnswer::said(2, "clarp-admin call ring: --oracle needs --context-file");
            }
            // A tool that waits asks again every moment with what it was called with: the
            // ring it placed the first time is the one it reads from then on.
            let waits = parsed.flags.contains("--wait") && tool.started_ms > 0;
            let tool_call = format!("{}:{}", tool.ppid, tool.started_ms);
            let placed = match desk.waited_for(&tool_call).filter(|_| waits) {
                Some(ring_id) => ring_id,
                None => {
                    let mut body = json!({
                        "reason": parsed.option("--reason"), "opening_line": parsed.option("--say"),
                    });
                    if let Some(agent) = parsed.option("--agent").filter(|agent| !agent.is_empty())
                    {
                        body["agent"] = json!(agent);
                    }
                    if live {
                        // What the ring is about is read here, where the tool was called,
                        // and sent whole: the Host checks it as it checks any.
                        let named = parsed.option("--context-file").unwrap_or_default();
                        match event_context(&written_from(tool, named)) {
                            Ok(context) => body["event_context"] = context,
                            Err(why) => {
                                let said = format!(
                                    "clarp-admin call ring: cannot use --context-file: {why}"
                                );
                                return ToolAnswer::said(2, &said);
                            }
                        }
                        body["conversation_mode"] = json!("agent_live_v1");
                    }
                    if parsed.flags.contains("--listen-first") {
                        body["opening_mode"] = json!("listen_first");
                    }
                    let rung = desk.ring(app, &own, &body).await;
                    let ring_id = match &rung {
                        Ok(Ok(answer)) => answer["ring"]["ring_id"].as_str().unwrap_or(""),
                        _ => "",
                    };
                    if !waits || ring_id.is_empty() {
                        return ring_said(rung);
                    }
                    desk.wait_for(&tool_call, ring_id, app.clock.now_ms());
                    ring_id.to_string()
                }
            };
            let looked = desk.rings(app, |rings, _, with, (out, _)| {
                rings.look_as((&placed, ADMINISTRATOR), &with.world, with.at.now_ms, out)
            });
            let looked = looked.await;
            let rings = matches!(&looked, Ok(Ok(seen)) if seen["ring"]["state"] == "ringing");
            if rings && app.clock.now_ms() < tool.started_ms + RING_WAITED_MS {
                return ToolAnswer::again(RING_ASKED_EVERY_MS);
            }
            desk.waited(&tool_call);
            ring_said(looked)
        }
        "ring-status" => {
            let parsed = match parse(rest, &[], &[], &["[ring_id]"]) {
                Ok(parsed) => parsed,
                Err(why) => return usage("[ring_id]", &why),
            };
            let ring_id = parsed.positional.first().cloned().unwrap_or_default();
            let looked = desk.rings(app, |rings, _, with, (out, _)| {
                rings.look_as((&ring_id, ADMINISTRATOR), &with.world, with.at.now_ms, out)
            });
            ring_said(looked.await)
        }
        "ring-cancel" => {
            let parsed = match parse(rest, &[], &[], &["ring_id"]) {
                Ok(parsed) => parsed,
                Err(why) => return usage("ring_id", &why),
            };
            let ring_id = &parsed.positional[0];
            let cancelled = desk.rings(app, |rings, _, with, (out, _)| {
                rings.cancel((&own, ring_id), with.at.now_ms, out)
            });
            ring_said(cancelled.await)
        }
        _ => {
            let parsed = match parse(rest, &[], &[], &["switch"]) {
                Ok(parsed) => parsed,
                Err(why) => return usage("{on,off,status}", &why),
            };
            let switch = parsed.positional[0].as_str();
            if !matches!(switch, "on" | "off" | "status") {
                let said = python::text(switch);
                let why = format!(
                    "argument switch: invalid choice: {said} (choose from 'on', 'off', 'status')"
                );
                return usage("{on,off,status}", &why);
            }
            let changed = desk.rings(app, |rings, _, with, (out, _)| match switch {
                "status" => Ok(rings.shown()),
                switch => rings.change(&json!({ "enabled": switch == "on" }), with.at.now_ms, out),
            });
            ring_said(changed.await)
        }
    }
}

/// `clarp-admin schedule list|add|toggle|remove`: an agent, or the owner, sets what an agent
/// is sent at set times (the skill `clarp-self-prompt`). Printed as the Python tool prints
/// it; what the Host refuses is said in a line, with exit 1.
pub(super) async fn schedule(app: &App, args: &[String]) -> ToolAnswer {
    let usage = |command: &str, line: &str, why: &str| {
        // The tool itself, or one of its commands, as argparse names it.
        let named = match command {
            "" => "clarp-admin schedule".to_string(),
            command => format!("clarp-admin schedule {command}"),
        };
        ToolAnswer::said(
            2,
            format!("usage: {named} [-h] {line}\n{named}: error: {why}"),
        )
    };
    let refused = |why: &str| ToolAnswer::said(1, format!("clarp-admin schedule: {why}"));
    let desk = app.schedules.clone();
    let Some((command, rest)) = args.split_first() else {
        let why = "the following arguments are required: schedule_command";
        return usage("", "{list,add,toggle,remove} ...", why);
    };
    match command.as_str() {
        "list" => {
            let parsed = match parse(rest, &["--session", "-s"], &[], &[]) {
                Ok(parsed) => parsed,
                Err(why) => return usage("list", "[--session SESSION]", &why),
            };
            let session = parsed.option("--session").or(parsed.option("-s"));
            let session = session.unwrap_or("").to_string();
            let listed = desk.ask(app, |schedules, _| {
                let listed = schedules.list(&session, "");
                listed.into_iter().cloned().collect::<Vec<_>>()
            });
            let listed = match listed.await {
                Ok(listed) => listed,
                Err(unavailable) => return refused(&unavailable.0),
            };
            if listed.is_empty() {
                return ToolAnswer::printed(0, "No scheduled jobs found.");
            }
            let mut lines = Vec::new();
            for schedule in listed {
                let status = if schedule.enabled {
                    "ENABLED"
                } else {
                    "DISABLED"
                };
                lines.push(format!(
                    "\u{2022} [{status}] {} (ID: {})",
                    schedule.name, schedule.schedule_id
                ));
                lines.push(format!(
                    "   Session: {} | Cron: {}",
                    schedule.session, schedule.cron_expression
                ));
                lines.push(format!("   Prompt:  {}", schedule.prompt));
                if let Some(next) = schedule.next_run_at.filter(|next| *next != 0) {
                    lines.push(format!("   Next:    {}", utc(next)));
                }
                lines.push(String::new());
            }
            ToolAnswer::printed(0, lines.join("\n"))
        }
        "add" => {
            let line = "--name NAME --cron CRON --prompt PROMPT [--disabled] session";
            let valued = ["--name", "-n", "--cron", "-c", "--prompt", "-p"];
            let parsed = match parse(rest, &valued, &["--disabled"], &["session"]) {
                Ok(parsed) => parsed,
                Err(why) => return usage("add", line, &why),
            };
            let given = |long: &str, short: &str| parsed.option(long).or(parsed.option(short));
            let (name, cron, prompt) = (
                given("--name", "-n"),
                given("--cron", "-c"),
                given("--prompt", "-p"),
            );
            let missing: Vec<&str> = [
                ("--name/-n", name),
                ("--cron/-c", cron),
                ("--prompt/-p", prompt),
            ]
            .into_iter()
            .filter(|(_, given)| given.is_none())
            .map(|(option, _)| option)
            .collect();
            if !missing.is_empty() {
                let why = format!(
                    "the following arguments are required: {}",
                    missing.join(", ")
                );
                return usage("add", line, &why);
            }
            let session = python::strip(&parsed.positional[0]).to_string();
            let said = |given: Option<&str>| python::strip(given.unwrap_or("")).to_string();
            let (name, cron, prompt) = (said(name), said(cron), said(prompt));
            if [&session, &name, &cron, &prompt]
                .iter()
                .any(|given| given.is_empty())
            {
                let why = "session, name, cron_expression, and prompt are required";
                return refused(&format!("HTTP 400: {why}"));
            }
            let enabled = !parsed.flags.contains("--disabled");
            let made = desk.create(app, (&session, &name, &cron, &prompt), enabled);
            match made.await {
                Ok(Ok(made)) => ToolAnswer::printed(
                    0,
                    format!(
                        "\u{2713} Created schedule '{}' ({}) for {session}",
                        made["name"].as_str().unwrap_or(""),
                        made["schedule_id"].as_str().unwrap_or("")
                    ),
                ),
                Ok(Err(why)) => refused(&format!("HTTP 400: {why}")),
                Err(unavailable) => refused(&unavailable.0),
            }
        }
        "toggle" => {
            let line = "[--enable] [--disable] schedule_id";
            let flags = ["--enable", "--disable"];
            let parsed = match parse(rest, &[], &flags, &["schedule_id"]) {
                Ok(parsed) => parsed,
                Err(why) => return usage("toggle", line, &why),
            };
            let (on, off) = (
                parsed.flags.contains("--enable"),
                parsed.flags.contains("--disable"),
            );
            if !on && !off {
                return ToolAnswer::said(1, "Must specify --enable or --disable");
            }
            let schedule_id = parsed.positional[0].clone();
            let change = clarp_kernel::schedules::Change {
                enabled: Some(on),
                ..Default::default()
            };
            let done = desk.ask(app, |schedules, now| {
                let done = schedules.update(&schedule_id, &change, now);
                done.map(|schedule| schedule.is_some())
            });
            match done.await {
                Ok(Ok(true)) => {
                    let word = if on { "enabled" } else { "disabled" };
                    ToolAnswer::printed(0, format!("\u{2713} Schedule {schedule_id} {word}"))
                }
                Ok(Ok(false)) => refused("HTTP 404: schedule not found"),
                Ok(Err(why)) => refused(&format!("HTTP 400: {why}")),
                Err(unavailable) => refused(&unavailable.0),
            }
        }
        "remove" => {
            let parsed = match parse(rest, &[], &[], &["schedule_id"]) {
                Ok(parsed) => parsed,
                Err(why) => return usage("remove", "schedule_id", &why),
            };
            let schedule_id = parsed.positional[0].clone();
            let removed = desk.ask(app, |schedules, _| schedules.delete(&schedule_id));
            match removed.await {
                // As the Python tool: removing what is not there is no failure.
                Ok(_) => ToolAnswer::printed(0, format!("\u{2713} Schedule {schedule_id} removed")),
                Err(unavailable) => refused(&unavailable.0),
            }
        }
        other => {
            let said = python::text(other);
            let why = format!(
                "argument schedule_command: invalid choice: {said} (choose from 'list', 'add', \
                 'toggle', 'remove')"
            );
            usage("", "{list,add,toggle,remove} ...", &why)
        }
    }
}
