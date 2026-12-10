//! Agent-to-agent prompts, delayed timers, user notes, session listing, model tuning, and turn control.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use clarp_backend::SESSION_ENV;
use clarp_kernel::python;
use clarp_protocol::requests::SendRequest;
use serde_json::{Value, json};

use super::{python_indented, refused_by_host, share_dir, shown, usage, utc};
use crate::artifact_tool::parse;
use crate::edge::{self, App};
use crate::ids;
use crate::peers::{self, Failed};
use crate::roster;
use crate::tools::{ToolAnswer, ToolCall};

const PROMPT_TIMER: &str = "--scheduled-prompt";

/// `pod-admin prompt`: a message to an agent of this Host, from an agent (`--from`) or
/// from something that runs by itself (`--origin`).
pub(crate) async fn prompt(
    app: &App,
    call: &ToolCall,
    args: &[String],
    owner_token: bool,
) -> ToolAnswer {
    let valued = [
        "--to", "--from", "--text", "--delay", "--origin", "--server",
    ];
    let parsed = match parse(args, &valued, &[PROMPT_TIMER], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let missing: Vec<&str> = ["--to", "--text"]
        .into_iter()
        .filter(|name| parsed.option(name).is_none())
        .collect();
    if !missing.is_empty() {
        return usage(&format!(
            "the following arguments are required: {}",
            missing.join(", ")
        ));
    }
    let origin = match parsed.option("--origin") {
        None => None,
        Some(origin @ ("automation" | "watcher")) => Some(origin),
        Some(other) => {
            return usage(&format!(
                "argument --origin: invalid choice: '{other}' (choose from 'automation', 'watcher')"
            ));
        }
    };
    let from = parsed.option("--from").filter(|from| !from.is_empty());
    if from.is_some() && origin.is_some() {
        return ToolAnswer::said(1, "--origin cannot be combined with --from");
    }
    if parsed
        .option("--delay")
        .is_some_and(|delay| !delay.is_empty())
    {
        let token = call
            .env
            .get(crate::turn_identity::TURN_ENV)
            .map(String::as_str);
        if let Some(sender) = from.and_then(|from| app.anyone(from)) {
            match crate::turn_identity::presented(app, token).await {
                Ok(Some(own)) if own.record.agent_id != sender.record.agent_id => {
                    let own = &own.record.session;
                    return ToolAnswer::said(
                        4,
                        format!(
                            "pod-admin prompt: this turn belongs to {own}, not the sender {}; use --from {own}; nothing was sent",
                            sender.record.session
                        ),
                    );
                }
                Err(why) => {
                    return ToolAnswer::said(
                        4,
                        format!("pod-admin prompt: {}; nothing was sent", why.message()),
                    );
                }
                _ => {}
            }
        }
        // The timer runs outside any turn. What an agent bound to a provider of its own
        // schedules for another agent is its words: it goes out under its name, whatever
        // `--from` says, so an agent that may not read it is given that it came and not what
        // it says, and another Host is refused it (`bound_privacy`). Its own timed wakeups
        // (`--to` itself) stay as they were asked.
        let own = match crate::turn_identity::presented(app, token).await {
            Ok(own) => own,
            Err(why) => {
                return ToolAnswer::said(
                    4,
                    format!("pod-admin prompt: {}; nothing was sent", why.message()),
                );
            }
        };
        let named = |named: Option<&str>| named.and_then(|named| app.anyone(python::strip(named)));
        let (to, sender) = (named(parsed.option("--to")), named(from));
        let server = parsed
            .option("--server")
            .is_some_and(|server| !server.is_empty());
        let bound_sender = delayed_sender(
            own.as_ref().map(|own| &own.record),
            to.as_ref().map(|to| &to.record),
            sender.as_ref().map(|sender| &sender.record),
            server,
        );
        let stamped;
        let parsed = match bound_sender {
            Some(session) => {
                // Its own arguments, with any `--from` and `--origin` left out (it is neither
                // another sender's nor an automation's), and itself as the sender.
                let mut sent: Vec<String> = Vec::with_capacity(args.len() + 2);
                let mut skip = false;
                for arg in args {
                    if std::mem::take(&mut skip) {
                        continue;
                    }
                    if arg == "--origin" || arg == "--from" {
                        skip = true;
                        continue;
                    }
                    if arg.starts_with("--origin=") || arg.starts_with("--from=") {
                        continue;
                    }
                    sent.push(arg.clone());
                }
                sent.extend(["--from".to_string(), session]);
                stamped = match parse(&sent, &valued, &[PROMPT_TIMER], &[]) {
                    Ok(parsed) => parsed,
                    Err(why) => return usage(&why),
                };
                &stamped
            }
            None => &parsed,
        };
        // The delayed prompt is sent by this Host's own tool, which finds the Host by the file
        // its installer wrote.
        let pod_exec = share_dir().join("tools/pod-admin");
        let executable = if pod_exec.is_file() {
            pod_exec
        } else {
            share_dir().join("tools/clarp-admin")
        };
        // It is told this Host and the token of the agents' tools, as a turn is, and never
        // finds the administrator's in the installer's file (#795).
        let told = delayed_prompt_env(app);
        return schedule_prompt(
            parsed,
            &executable,
            app.clock.now_ms(),
            &told,
            async |args| {
                if !tokio::fs::metadata(&executable)
                    .await
                    .is_ok_and(|file| file.is_file())
                {
                    return Err(
                        "could not schedule prompt: this Host's pod-admin tool is missing".into(),
                    );
                }
                launch_prompt(args, &told).await
            },
        )
        .await;
    }
    let to = parsed.option("--to").unwrap_or_default();
    // The delayed tool runs without its original turn token. Unattributed wakeups and
    // self-prompts are background work, including when the command names its own sender.
    let waits_for_resume = from.is_none_or(|from| {
        let (from, to) = (python::strip(from), python::strip(to));
        from == to
            || app
                .anyone(from)
                .zip(app.anyone(to))
                .is_some_and(|(sender, target)| sender.record.agent_id == target.record.agent_id)
    });
    let request = SendRequest {
        session: to.to_string(),
        text: parsed.option("--text").unwrap_or_default().to_string(),
        queue_if_busy: waits_for_resume.then_some(true),
        // One id for the message, however often the tool has to ask.
        client_msg_id: Some(format!("clarp-admin-{}", ids::hex(8))),
        synthesize_audio: Some(false),
        hands_free: Some(false),
        origin: Some(if from.is_some() {
            "agent".to_string()
        } else {
            origin.unwrap_or("automation").to_string()
        }),
        sender: from.map(|from| json!(from)),
        ..SendRequest::default()
    };
    // For an agent of another Host the owner named: that Host's own send.
    if let Some(server) = parsed
        .option("--server")
        .filter(|server| !server.is_empty())
    {
        // Another Host reads no word of an agent bound to a provider of its own: one that
        // sends there, or is named as the sender, is refused (`bound_privacy`).
        let caller = crate::bound_privacy::reader_of_call(app, call, owner_token).await;
        let caller = caller
            .ok()
            .and_then(|reader| reader.agent_id().map(str::to_string));
        let named = from.and_then(|from| app.anyone(python::strip(from)));
        let directory = app.fleet.directory();
        let bound = directory
            .members
            .iter()
            .find(|member| Some(&member.record.agent_id) == caller.as_ref())
            .cloned()
            .into_iter()
            .chain(named)
            .find(|member| member.record.bound());
        if let Some(bound) = bound {
            return ToolAnswer::said(
                4,
                format!(
                    "pod-admin prompt: the Host refused it (HTTP 409): {}: {} Another Host \
                     reads none of its words.",
                    crate::bound_privacy::REFUSED,
                    crate::bound_privacy::refusal_words(&bound.record.persona)
                ),
            );
        }
        let mut payload = json!(request);
        payload["force_session"] = json!(true);
        return match peers::send(app, server, payload).await {
            Ok(answer) => {
                ToolAnswer::printed(0, serde_json::to_string_pretty(&answer).unwrap_or_default())
            }
            Err(Failed::Unknown(name)) => ToolAnswer::said(
                1,
                format!("pod-admin prompt: unknown or disabled peer: {name}"),
            ),
            Err(Failed::Refused { status, detail }) => ToolAnswer::said(
                4,
                format!("pod-admin prompt: the Host refused it (HTTP {status}): {detail}"),
            ),
            Err(Failed::Down(why)) => ToolAnswer::said(
                5,
                format!(
                    "pod-admin prompt: {why}. It may have arrived: do not send it again \
                     without looking"
                ),
            ),
        };
    }
    // Made from the agent's own turn, by the token the turn gave its tools: the Host knows
    // whose message it is (`coordination::principal`).
    let token = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str);
    let sent = match crate::coordination::made(app, token, false, false, owner_token).await {
        Ok(mut made) => {
            made.housekeeping = if from.is_some() {
                waits_for_resume
            } else {
                parsed.flags.contains(PROMPT_TIMER)
            };
            edge::send_from(app, request, &made).await
        }
        Err(failed) => Err(failed),
    };
    match sent {
        Ok(sent) => match serde_json::to_string_pretty(&sent) {
            Ok(shown) => ToolAnswer::printed(0, shown),
            Err(error) => ToolAnswer::said(1, format!("pod-admin prompt: {error}")),
        },
        Err(refused) if refused.status().is_client_error() => ToolAnswer::said(
            4,
            format!(
                "pod-admin prompt: the Host refused it (HTTP {}): {}",
                refused.status().as_u16(),
                refused.message()
            ),
        ),
        Err(failed) => ToolAnswer::said(
            1,
            format!(
                "pod-admin prompt: the Host could not do it: {}",
                failed.message()
            ),
        ),
    }
}

/// Whom a delayed prompt scheduled from a turn of `own` goes out as, where it is not as it was
/// asked: an agent bound to a provider of its own sends its words under its own name, whatever
/// `--from` says (`bound_privacy`). Its own timed wakeups (`--to` itself) stay as asked, so
/// they stay automation, but only on this Host: with `--server`, `--to` names an agent of
/// another Host, which may bear its name. `None`: as asked.
pub(super) fn delayed_sender(
    own: Option<&crate::fleet::AgentRecord>,
    to: Option<&crate::fleet::AgentRecord>,
    from: Option<&crate::fleet::AgentRecord>,
    server: bool,
) -> Option<String> {
    let own = own.filter(|own| own.bound())?;
    let is_own = |named: Option<&crate::fleet::AgentRecord>| {
        named.is_some_and(|named| named.agent_id == own.agent_id)
    };
    let to_itself = !server && is_own(to);
    (!to_itself && !is_own(from)).then(|| own.session.clone())
}

pub(super) fn parse_delay(value: &str) -> Result<i64, String> {
    let (count, scale) = value
        .strip_suffix('s')
        .map(|count| (count, 1))
        .or_else(|| value.strip_suffix('m').map(|count| (count, 60)))
        .or_else(|| value.strip_suffix('h').map(|count| (count, 3_600)))
        .filter(|(count, _)| !count.is_empty())
        .ok_or("delay must look like 30s, 5m, or 2h")?;
    let seconds = python::int(count)
        .ok_or_else(|| {
            format!(
                "invalid literal for int() with base 10: {}",
                python::text(count)
            )
        })?
        .checked_mul(scale)
        .and_then(|seconds| i64::try_from(seconds).ok())
        .ok_or("delay is out of range")?;
    Ok(seconds)
}

/// What a delayed prompt's timer is told of this Host: where it listens and the token of the
/// agents' tools, by the names a tool reads (`CLARP_HOST_ADDR`, `CLARP_TOOL_TOKEN`). None on a
/// Host without a token, whose tools present none.
fn delayed_prompt_env(app: &App) -> Vec<(String, String)> {
    crate::tool_env(&app.config.listen.to_string(), &app.config.auth_token)
        .into_iter()
        .filter(|(name, _)| name == crate::TOOL_ADDR_ENV || name == crate::TOOL_TOKEN_ENV)
        .collect()
}

/// Schedules a delayed prompt as a timer of the user's. `told`: what the timer's tool is told,
/// each named to the scheduler by its name alone (`--setenv=NAME`, its value taken from the
/// scheduler's own environment, which [`launch_prompt`] sets), so that no value is on a
/// command line.
pub(super) async fn schedule_prompt(
    parsed: &crate::artifact_tool::Parsed,
    executable: &Path,
    now_ms: i64,
    told: &[(String, String)],
    launch: impl AsyncFnOnce(Vec<OsString>) -> Result<(), String>,
) -> ToolAnswer {
    let delay = parsed.option("--delay").unwrap_or_default();
    let to = parsed.option("--to").unwrap_or_default();
    let text = parsed.option("--text").unwrap_or_default();
    let args = (|| {
        let seconds = parse_delay(delay)?;
        let mut args = vec![
            OsString::from("--user"),
            OsString::from("--collect"),
            OsString::from("--expand-environment=no"),
            OsString::from(format!("--unit=clarp-prompt-{}", ids::hex(6))),
        ];
        if seconds == 0 {
            args.push("--property=Type=exec".into());
        } else {
            let due = seconds
                .checked_mul(1_000)
                .and_then(|ms| now_ms.checked_add(ms))
                .and_then(|at| at.checked_add(999))
                .ok_or("delay is out of range")?;
            jiff::Timestamp::from_millisecond(due).map_err(|e| e.to_string())?;
            args.push(format!("--on-calendar={}", utc(due)).into());
            args.push("--timer-property=AccuracySec=1s".into());
        }
        for (name, _) in told {
            args.push(format!("--setenv={name}").into());
        }
        args.push("--".into());
        args.push(executable.into());
        args.extend(["prompt", "--to", to, "--text", text].map(OsString::from));
        if ["--from", "--server"]
            .into_iter()
            .all(|name| parsed.option(name).is_none_or(str::is_empty))
        {
            // The timer re-enters the tool without the original call's provenance.
            args.push(PROMPT_TIMER.into());
        }
        for name in ["--from", "--origin", "--server"] {
            if let Some(value) = parsed.option(name).filter(|value| !value.is_empty()) {
                args.extend([name, value].map(OsString::from));
            }
        }
        Ok::<_, String>(args)
    })();
    let result = match args {
        Ok(args) => launch(args).await,
        Err(why) => Err(why),
    };
    match result {
        Ok(()) => ToolAnswer::printed(0, format!("scheduled prompt to {to} after {delay}")),
        Err(why) => ToolAnswer::said(1, why),
    }
}

async fn launch_prompt(args: Vec<OsString>, told: &[(String, String)]) -> Result<(), String> {
    // Through the shared constructor: no turn's identity rides along into the scheduler. What
    // the timer is told is set here, and named alone in `args`.
    let mut scheduler = tokio::process::Command::from(crate::child::command("systemd-run"));
    scheduler.envs(told.iter().map(|(name, value)| (name, value)));
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        scheduler.args(args).kill_on_drop(true).output(),
    )
    .await
    .map_err(|_| "could not confirm the scheduled prompt".to_string())?
    .map_err(|error| format!("could not schedule prompt: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    let error = error.trim();
    Err(if error.is_empty() {
        "could not schedule prompt".into()
    } else {
        error.into()
    })
}

/// `pod-admin tell-user --from SESSION --text TEXT`: a note for the user in the agent's own
/// chat, shown and notified whatever turn it is in. Only from the agent's own running turn:
/// the Host knows it by the token the turn gave its tools.
pub(super) async fn tell_user(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: pod-admin tell-user [-h] --from FROM_SESSION --text TEXT\n\
                 pod-admin tell-user: error: {why}"
            ),
        )
    };
    let parsed = match parse(args, &["--from", "--text"], &[], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let missing: Vec<&str> = ["--from", "--text"]
        .into_iter()
        .filter(|name| parsed.option(name).is_none())
        .collect();
    if !missing.is_empty() {
        return usage(&format!(
            "the following arguments are required: {}",
            missing.join(", ")
        ));
    }
    let body = json!({
        "session": parsed.option("--from").unwrap_or_default(),
        "text": parsed.option("--text").unwrap_or_default(),
        "note_id": call.note_id.clone().unwrap_or_else(|| format!("tell-{}", ids::hex(8))),
    });
    let token = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str);
    match crate::coordination::leave_note(app, &body, token).await {
        Ok(answer) => shown(&answer),
        Err(refused) if refused.status().is_client_error() => ToolAnswer::said(
            4,
            format!(
                "pod-admin tell-user: the Host refused it (HTTP {}): {}",
                refused.status().as_u16(),
                refused.message()
            ),
        ),
        Err(failed) => ToolAnswer::said(
            1,
            format!(
                "pod-admin tell-user: the Host could not do it: {}",
                failed.message()
            ),
        ),
    }
}

const RESUME_USAGE: &str = "usage: pod-admin resume [-h] --session SESSION [--from FROM_SESSION]";
const STOP_RESUME: &str =
    "Use pod-admin resume --session SESSION [--from FROM_SESSION] to resume the queue.";

pub(crate) fn stop_resume_help(args: &[String]) -> Option<ToolAnswer> {
    let (command, args) = args.split_first()?;
    if !matches!(command.as_str(), "stop" | "resume") {
        return None;
    }
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => break,
            "--session" | "--from" | "--reason" => {
                args.next();
            }
            "-h" | "--help" if command == "resume" => {
                return Some(ToolAnswer::printed(0, RESUME_USAGE));
            }
            "-h" | "--help" => {
                return Some(ToolAnswer::printed(
                    0,
                    format!(
                        "usage: pod-admin stop [-h] --session SESSION --reason REASON [--from FROM_SESSION]\n{STOP_RESUME}"
                    ),
                ));
            }
            _ => {}
        }
    }
    None
}

pub(super) async fn resume(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let usage = |why| {
        ToolAnswer::said(
            2,
            format!("{RESUME_USAGE}\npod-admin resume: error: {why}"),
        )
    };
    let parsed = match parse(args, &["--session", "--from"], &[], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(why),
    };
    let Some(session) = parsed.option("--session") else {
        return usage("the following arguments are required: --session".to_string());
    };
    let claimed = parsed
        .option("--from")
        .filter(|from| !from.is_empty())
        .map_or(Value::Null, |from| json!(format!("agent:{from}")));
    let token = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str);
    let by = match crate::controls::control_of(
        app,
        crate::controls::Caller::Claimed,
        token,
        Some(&claimed),
        None,
    )
    .await
    {
        Ok(by) => by,
        Err(why) => return ToolAnswer::said(1, why.message()),
    };
    let asked = json!({"id": session, "kind": "clarp", "action": "unpause"});
    let (status, answer) = crate::seats::resume_as(app, &asked, &by.actor).await;
    if status == 200 {
        ToolAnswer::printed(0, python_indented(&answer))
    } else {
        refused_by_host(status, &answer)
    }
}

/// `pod-admin stop` and `pod-admin repair` (`--session --reason [--from]`): an agent stops
/// another's turn, or gives back a turn of another that nothing runs, saying who acts (`--from`,
/// recorded as `agent:<it>`; the user where it is not given) and why. Asked with the token of the
/// turn the command runs in, as the Python tool asks it (`X-Clarp-Turn`), so that an agent is
/// known by its turn and not by its word. What is printed is the Python tool's: the answer, as
/// `json.dumps(answer, indent=2)` writes it, or the refusal it does not catch.
pub(super) async fn control(app: &App, call: &ToolCall, command: &str, args: &[String]) -> ToolAnswer {
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: pod-admin {command} [-h] --session SESSION --reason REASON \
                 [--from FROM_SESSION]\npod-admin {command}: error: {why}"
            ),
        )
    };
    let parsed = match parse(args, &["--session", "--reason", "--from"], &[], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let missing: Vec<&str> = ["--session", "--reason"]
        .into_iter()
        .filter(|name| parsed.option(name).is_none())
        .collect();
    if !missing.is_empty() {
        let why = format!(
            "the following arguments are required: {}",
            missing.join(", ")
        );
        return usage(&why);
    }
    let session = parsed.option("--session").unwrap_or_default();
    let actor = match parsed.option("--from") {
        Some(from) if !from.is_empty() => format!("agent:{from}"),
        _ => "user".to_string(),
    };
    let body = json!({ "session": session, "actor": actor, "reason": parsed.option("--reason") });
    let token = call.env.get(crate::turn_identity::TURN_ENV);
    let token = token.map(String::as_str).filter(|token| !token.is_empty());
    let answered = if command == "stop" {
        let by = crate::controls::control_of(
            app,
            crate::controls::Caller::Claimed,
            token,
            body.get("actor"),
            body.get("reason"),
        );
        match by.await {
            Ok(by) => crate::controls::stop(app, session, by, true)
                .await
                .map(|stopped| {
                    json!({
                        "ok": stopped.ok, "terminated": stopped.terminated,
                        "stop_actor": stopped.stop_actor,
                        "stop_actor_verified": stopped.stop_actor_verified,
                        "stop_reason": stopped.stop_reason, "goals_paused": stopped.goals_paused,
                        "queue_paused": stopped.queue_paused, "text": stopped.text,
                    })
                }),
            Err(refused) => Err(refused),
        }
    } else {
        let data = body.as_object().cloned().unwrap_or_default();
        crate::controls::repair(app, &data, crate::controls::Caller::Claimed, token).await
    };
    match answered {
        Ok(answer) => ToolAnswer::printed(0, python_indented(&answer)),
        // The Python tool does not catch a refusal: it ends on its words.
        Err(refused) => {
            let status = refused.status();
            let words = status.canonical_reason().unwrap_or("Error");
            let said = format!(
                "urllib.error.HTTPError: HTTP Error {}: {words}",
                status.as_u16()
            );
            ToolAnswer::said(1, said)
        }
    }
}

/// `pod-admin sessions`: the agents of this Host, by their names: what an agent reads
/// before it writes to another.
pub(super) fn sessions(app: &App) -> ToolAnswer {
    let directory = app.fleet.directory();
    let mut records: Vec<_> = directory
        .members
        .iter()
        .map(|member| &member.record)
        .collect();
    records.sort_by(|a, b| (&a.persona, &a.session).cmp(&(&b.persona, &b.session)));
    let listed: Vec<Value> = records
        .into_iter()
        .map(|record| {
            json!({
                "session": record.session,
                "agent_id": record.agent_id,
                "persona": record.persona,
                "backend": record.backend,
                "cwd": record.cwd,
            })
        })
        .collect();
    shown(&json!(listed))
}

/// `pod-admin model [MODEL] [--effort EFFORT] [--session SESSION]`: shows or sets an
/// agent's model and effort; with no session, those of the agent that calls. `default`
/// clears one back to the tool's own choice. A change holds from the agent's next turn:
/// the turn that runs the command keeps what it was started with.
pub(super) async fn model(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let parsed = match parse(args, &["--effort", "--session"], &[], &["[model]"]) {
        Ok(parsed) => parsed,
        Err(why) => {
            return ToolAnswer::said(
                2,
                format!(
                    "usage: pod-admin model [-h] [--effort EFFORT] [--session SESSION] [model]\n\
                     pod-admin model: error: {why}"
                ),
            );
        }
    };
    let own = call.env.get(SESSION_ENV).map_or("", String::as_str);
    let session = parsed.option("--session").unwrap_or(own).trim().to_string();
    if session.is_empty() {
        return ToolAnswer::said(
            1,
            "no session: pass --session (CLAUDE_PWA_SESSION is unset)",
        );
    }
    let Some(member) = app.member(&session) else {
        return ToolAnswer::said(1, format!("no such agent session: {session}"));
    };
    let cleared = |said: &str| {
        if said == "default" {
            String::new()
        } else {
            said.to_string()
        }
    };
    let mut asked = roster::Fields::new();
    asked.insert("session".to_string(), json!(session));
    if let Some(model) = parsed.positional.first() {
        asked.insert("model".to_string(), json!(cleared(model)));
    }
    if let Some(effort) = parsed.option("--effort") {
        asked.insert("effort".to_string(), json!(cleared(effort)));
    }
    if asked.len() == 1 {
        // Which models a tool offers, this Host does not know yet: it lists none, and
        // takes the name it is given.
        return shown(&json!({
            "session": session,
            "backend": member.record.backend,
            "model": member.record.model,
            "effort": member.record.effort,
            "available": [],
        }));
    }
    match roster::tune(app, &asked).await {
        Ok(mut result) => {
            result["session"] = json!(session);
            result["applies"] = json!("next turn");
            shown(&result)
        }
        Err(refused) => {
            let (status, detail) = refused.answered();
            ToolAnswer::said(1, format!("model change refused (HTTP {status}): {detail}"))
        }
    }
}
