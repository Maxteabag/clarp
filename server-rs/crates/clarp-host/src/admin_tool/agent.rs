//! `clarp-admin agent`, `persona`, and `portrait` commands.

use clarp_backend::SESSION_ENV;
use clarp_kernel::python;
use serde_json::{Value, json};

use super::{named_from, not_here, refused_by_host, shown, written_from};
use crate::artifact_tool::parse;
use crate::edge::{self, App};
use crate::ids;
use crate::roster;
use crate::tools::{ToolAnswer, ToolCall};

/// `clarp-admin agent create NAME [--parent SESSION] [--role agent|helper] [--cwd DIR]
/// [--backend B] [--model M] [--effort E] [--session S] [--voice-id V] [--test]`: makes an agent;
/// with `--parent` and `--role helper`, a helper of that agent. This is how an agent makes
/// another (the skill `clarp-sub-agents`).
async fn agent_create(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let valued = [
        "--parent",
        "--role",
        "--cwd",
        "--backend",
        "--model",
        "--effort",
        "--session",
        "--voice-id",
        "--codex-home",
        "--codex-provider",
        "--agy-home",
        "--agy-provider",
        "--cloud-speech",
    ];
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin agent create [-h] [--parent PARENT] [--role {{agent,helper}}] \
                 [--cwd CWD] [--backend BACKEND] [--model MODEL] [--effort EFFORT] \
                 [--session SESSION] [--voice-id VOICE_ID] [--codex-home CODEX_HOME] \
                 [--codex-provider CODEX_PROVIDER] [--agy-home AGY_HOME] \
                 [--agy-provider AGY_PROVIDER] [--cloud-speech {{on,off}}] [--test] name\n\
                 clarp-admin agent create: error: {why}"
            ),
        )
    };
    let parsed = match parse(args, &valued, &["--test"], &["name"]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let role = match parsed.option("--role") {
        None => None,
        Some(role @ ("agent" | "helper")) => Some(role),
        Some(other) => {
            return usage(&format!(
                "argument --role: invalid choice: '{other}' (choose from 'agent', 'helper')"
            ));
        }
    };
    if role == Some("helper") && parsed.option("--parent").is_none() {
        return ToolAnswer::said(1, "--role helper needs --parent SESSION");
    }
    // A helper is a working identity, not a contact: no voice unless one is asked for.
    let mut asked = roster::Fields::new();
    let name = parsed.positional.first().cloned().unwrap_or_default();
    asked.insert("name".to_string(), json!(name));
    if parsed.flags.contains("--test") {
        asked.insert("test".to_string(), json!(true));
    }
    asked.insert("synthesize_audio".to_string(), json!(false));
    for key in [
        "cwd", "backend", "model", "effort", "parent", "role", "session",
    ] {
        if let Some(value) = parsed.option(&format!("--{key}")) {
            asked.insert(key.to_string(), json!(value));
        }
    }
    let voice = parsed.option("--voice-id").unwrap_or("{}");
    asked.insert("voice_id".to_string(), json!(voice));
    // A Codex or Antigravity agent on a model provider of its own: its home is named from where
    // the tool was called, as a working directory is.
    if let Some(home) = parsed
        .option("--codex-home")
        .filter(|home| !home.is_empty())
    {
        asked.insert("codex_home".to_string(), json!(named_from(call, home)));
    }
    if let Some(provider) = parsed.option("--codex-provider") {
        asked.insert("codex_provider".to_string(), json!(provider));
    }
    if let Some(home) = parsed.option("--agy-home").filter(|home| !home.is_empty()) {
        asked.insert("agy_home".to_string(), json!(named_from(call, home)));
    }
    if let Some(provider) = parsed.option("--agy-provider") {
        asked.insert("agy_provider".to_string(), json!(provider));
    }
    match parsed.option("--cloud-speech") {
        None => {}
        Some(said @ ("on" | "off")) => {
            asked.insert("cloud_speech".to_string(), json!(said == "on"));
        }
        Some(other) => {
            return usage(&format!(
                "argument --cloud-speech: invalid choice: '{other}' (choose from 'on', 'off')"
            ));
        }
    }
    // A directory is named from where the tool was called.
    if let Some(cwd) = parsed.option("--cwd").filter(|cwd| !cwd.is_empty()) {
        asked.insert("cwd".to_string(), json!(named_from(call, cwd)));
    }
    let turn = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str);
    if let Err(why) =
        crate::fleet::delegations::lineage(app, parsed.option("--parent").unwrap_or(""), turn).await
    {
        return refused_by_host(why.status().as_u16(), &json!({"error":why.message()}));
    }
    match edge::make_agent(app, &asked).await {
        Ok(made) => shown(&made),
        Err((status, why)) => refused_by_host(status.as_u16(), &why),
    }
}

/// `clarp-admin agent fork [NAME] (--task TEXT | --task-file FILE | --spec FILE) [--count N]
/// [--worktree REPO:BRANCH] [--cwd DIR] [--from SESSION] [--backend B] [--model M]
/// [--effort E]`: the agent that calls it forks itself into helpers that start from its
/// conversation and each get a task (the skill `clarp-sub-agents`). What it asks of the Host
/// is what the Python tool asks (`agent_fork_request`), and it prints the Host's answer as
/// that tool does: exit 1 when a child was not made.
async fn agent_fork(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let valued = [
        "--task",
        "--task-file",
        "--count",
        "--spec",
        "--worktree",
        "--cwd",
        "--from",
        "--backend",
        "--model",
        "--effort",
    ];
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin agent fork [-h] [--task TASK] [--task-file TASK_FILE] \
                 [--count COUNT] [--spec SPEC] [--worktree WORKTREE] [--cwd CWD] \
                 [--from FROM_SESSION] [--backend BACKEND] [--model MODEL] [--effort EFFORT] \
                 [name]\n\
                 clarp-admin agent fork: error: {why}"
            ),
        )
    };
    let parsed = match parse(args, &valued, &[], &["[name]"]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let count = match parsed.whole("--count") {
        Ok(count) => count.unwrap_or(0),
        Err(why) => return usage(&why),
    };
    let stopped = |why: String| ToolAnswer::said(1, why);
    // What was given, and is something.
    let given = |name: &str| parsed.option(name).filter(|value| !value.is_empty());
    let told = |name: &str| call.env.get(name).map(String::as_str);
    let own = told("CLARP_SESSION").filter(|session| !session.is_empty());
    let own = own.or_else(|| told(SESSION_ENV).filter(|session| !session.is_empty()));
    let Some(parent) = given("--from").or(own) else {
        return stopped("agent fork needs --from SESSION or $CLARP_SESSION".to_string());
    };
    let read = |path: &str| {
        let file = written_from(call, path);
        std::fs::read_to_string(&file).map_err(|error| {
            stopped(format!(
                "clarp-admin agent fork: {}: {error}",
                file.display()
            ))
        })
    };
    let mut asked = roster::Fields::new();
    if let Some(spec) = given("--spec") {
        if spec == "-" {
            // A tool of this Host is a pipe to it, and what is piped into the tool is not
            // carried along.
            let why = "agent fork: --spec - (the list on standard input) is not read on this \
                       Host (the Rust Host): write the list to a file and name the file. \
                       Nothing was done.";
            return stopped(why.to_string());
        }
        let raw = match read(spec) {
            Ok(raw) => raw,
            Err(why) => return why,
        };
        let children = match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(mut whole)) => whole.remove("children").unwrap_or(Value::Null),
            Ok(children) => children,
            Err(error) => {
                return stopped(format!(
                    "clarp-admin agent fork: --spec is not JSON: {error}"
                ));
            }
        };
        if !children
            .as_array()
            .is_some_and(|children| !children.is_empty())
        {
            let why = "--spec must hold a JSON list of {name, task, ...} children";
            return stopped(why.to_string());
        }
        asked.insert("children".to_string(), children);
    } else {
        let task = match given("--task-file") {
            Some(file) => match read(file) {
                Ok(task) => python::strip(&task).to_string(),
                Err(why) => return why,
            },
            None => python::strip(parsed.option("--task").unwrap_or("")).to_string(),
        };
        if task.is_empty() {
            let why = "agent fork needs --task TEXT, --task-file FILE or --spec FILE";
            return stopped(why.to_string());
        }
        let Some(name) = parsed.positional.first().filter(|name| !name.is_empty()) else {
            return stopped("agent fork needs a NAME (or --spec FILE)".to_string());
        };
        let mut child = roster::Fields::new();
        child.insert("name".to_string(), json!(name));
        child.insert("task".to_string(), json!(task));
        if let Some(cwd) = given("--cwd") {
            child.insert("cwd".to_string(), json!(named_from(call, cwd)));
        }
        if let Some(tree) = given("--worktree") {
            let Some((repo, branch)) = tree
                .rsplit_once(':')
                .filter(|(repo, branch)| !repo.is_empty() && !branch.is_empty())
            else {
                return stopped("--worktree must be REPO:BRANCH".to_string());
            };
            let tree = json!({ "repo": named_from(call, repo), "branch": branch });
            child.insert("worktree".to_string(), tree);
        }
        if count == 0 {
            asked.insert("children".to_string(), json!([child]));
        } else {
            // So many of the one task: the Host names them and gives each its branch.
            asked.insert("count".to_string(), json!(count));
            asked.append(&mut child);
        }
    }
    for key in ["backend", "model", "effort"] {
        if let Some(value) = given(&format!("--{key}")) {
            asked.insert(key.to_string(), json!(value));
        }
    }
    let turn = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str);
    if let Err(why) = crate::fleet::delegations::lineage(app, parent, turn).await {
        return refused_by_host(why.status().as_u16(), &json!({"error":why.message()}));
    }
    match crate::forks::fork_agent(app, parent, &Value::Object(asked)).await {
        Ok(answer) => {
            let children = answer["children"].as_array();
            let failed = children.is_some_and(|children| {
                let mut children = children.iter();
                children.any(|child| child.get("error").is_some())
            });
            let mut said = shown(&answer);
            said.exit = if failed { 1 } else { said.exit };
            said
        }
        Err((status, why)) => refused_by_host(status.as_u16(), &why),
    }
}

/// `clarp-admin agent helper-state SESSION [done|failed|running] [--from SESSION]`: shows
/// who made an agent and how its work stands, or marks a helper. `--from` names the agent
/// that marks it, which has to be the one that made it.
async fn agent_helper_state(app: &App, args: &[String]) -> ToolAnswer {
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin agent helper-state [-h] [--from FROM_SESSION] \
                 session [{{done,failed,running}}]\n\
                 clarp-admin agent helper-state: error: {why}"
            ),
        )
    };
    let parsed = match parse(args, &["--from"], &[], &["session", "[state]"]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let session = parsed.positional.first().cloned().unwrap_or_default();
    let answered = match parsed.positional.get(1).map(String::as_str) {
        None => roster::lineage(app, &session),
        Some(state @ ("done" | "failed" | "running")) => {
            let mut asked = roster::Fields::new();
            asked.insert("session".to_string(), json!(session));
            asked.insert("state".to_string(), json!(state));
            if let Some(by) = parsed.option("--from").filter(|by| !by.is_empty()) {
                asked.insert("by".to_string(), json!(by));
            }
            roster::mark_helper(app, &asked).await
        }
        Some(other) => {
            return usage(&format!(
                "argument state: invalid choice: '{other}' (choose from 'done', 'failed', 'running')"
            ));
        }
    };
    match answered {
        Ok(answer) => shown(&answer),
        Err(refused) => {
            let (status, body) = refused.answered();
            ToolAnswer::said(1, format!("clarp-admin: HTTP {status}: {body}"))
        }
    }
}

/// `clarp-admin agent transit --session S --backend B [--model M] [--effort E]`: moves an agent
/// to another backend with its conversation ([`crate::agent_transit`]), waits until the change
/// is done or failed, and prints its last state; exits 1 when it failed or was refused.
async fn agent_transit(app: &App, args: &[String]) -> ToolAnswer {
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin agent transit [-h] --session SESSION --backend BACKEND \
                 [--model MODEL] [--effort EFFORT]\n\
                 clarp-admin agent transit: error: {why}"
            ),
        )
    };
    let parsed = match parse(
        args,
        &["--session", "--backend", "--model", "--effort"],
        &[],
        &[],
    ) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let mut asked = roster::Fields::new();
    for (flag, key) in [("--session", "session"), ("--backend", "backend")] {
        let Some(said) = parsed.option(flag).filter(|said| !said.trim().is_empty()) else {
            return usage(&format!("the following arguments are required: {flag}"));
        };
        asked.insert(key.to_string(), json!(said));
    }
    // No model: the tool's default.
    asked.insert(
        "model".to_string(),
        json!(parsed.option("--model").unwrap_or("")),
    );
    if let Some(effort) = parsed.option("--effort") {
        asked.insert("effort".to_string(), json!(effort));
    }
    asked.insert("request_id".to_string(), json!(ids::uuid()));
    match crate::agent_transit::start_and_wait(app, &asked).await {
        Ok(state) if state["phase"] == "done" => shown(&state),
        Ok(state) => ToolAnswer::said(1, python::dumps(&state)),
        Err(refused) => {
            let (status, body) = refused.answered();
            ToolAnswer::said(1, format!("clarp-admin: HTTP {status}: {body}"))
        }
    }
}

/// `clarp-admin agent provider --session S [--codex-home DIR --codex-provider NAME |
/// --agy-home DIR --agy-provider NAME | --clear] [--cloud-speech on|off|default]`: binds a
/// Codex or `agy-acp` agent to a model provider of its own, or lets it go, and says whether its
/// words may be spoken in the cloud ([`roster::bind`]); prints the Host's answer.
async fn agent_provider(
    app: &App,
    call: &ToolCall,
    args: &[String],
    owner_token: bool,
) -> ToolAnswer {
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin agent provider [-h] --session SESSION \
                 [--codex-home CODEX_HOME] [--codex-provider CODEX_PROVIDER] \
                 [--agy-home AGY_HOME] [--agy-provider AGY_PROVIDER] [--clear] \
                 [--cloud-speech {{on,off,default}}] [--reader READER] \
                 [--no-reader READER]\n\
                 clarp-admin agent provider: error: {why}"
            ),
        )
    };
    let valued = [
        "--session",
        "--codex-home",
        "--codex-provider",
        "--agy-home",
        "--agy-provider",
        "--cloud-speech",
        "--reader",
        "--no-reader",
    ];
    let parsed = match parse(args, &valued, &["--clear"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let Some(session) = parsed
        .option("--session")
        .filter(|said| !said.trim().is_empty())
    else {
        return usage("the following arguments are required: --session");
    };
    let mut asked = roster::Fields::new();
    asked.insert("session".to_string(), json!(session));
    if parsed.flags.contains("--clear") {
        asked.insert("codex_home".to_string(), Value::Null);
        asked.insert("codex_provider".to_string(), Value::Null);
        asked.insert("agy_home".to_string(), Value::Null);
        asked.insert("agy_provider".to_string(), Value::Null);
    } else {
        if let Some(home) = parsed
            .option("--codex-home")
            .filter(|home| !home.is_empty())
        {
            asked.insert("codex_home".to_string(), json!(named_from(call, home)));
        }
        if let Some(provider) = parsed.option("--codex-provider") {
            asked.insert("codex_provider".to_string(), json!(provider));
        }
        if let Some(home) = parsed.option("--agy-home").filter(|home| !home.is_empty()) {
            asked.insert("agy_home".to_string(), json!(named_from(call, home)));
        }
        if let Some(provider) = parsed.option("--agy-provider") {
            asked.insert("agy_provider".to_string(), json!(provider));
        }
    }
    match parsed.option("--cloud-speech") {
        None => {}
        Some("default") => {
            asked.insert("cloud_speech".to_string(), Value::Null);
        }
        Some(said @ ("on" | "off")) => {
            asked.insert("cloud_speech".to_string(), json!(said == "on"));
        }
        Some(other) => {
            return usage(&format!(
                "argument --cloud-speech: invalid choice: '{other}' (choose from 'on', 'off', 'default')"
            ));
        }
    }
    // The agents it lets read it while it is bound, or stops (sessions, by commas): the
    // owner's word is done; an agent's asks the owner on a card.
    for (flag, key) in [
        ("--reader", "add_readers"),
        ("--no-reader", "remove_readers"),
    ] {
        if let Some(named) = parsed.option(flag) {
            let named: Vec<&str> = named
                .split(',')
                .map(str::trim)
                .filter(|said| !said.is_empty())
                .collect();
            asked.insert(key.to_string(), json!(named));
        }
    }
    let reader = crate::bound_privacy::reader_of_call(app, call, owner_token).await;
    let reader = reader.unwrap_or(crate::bound_privacy::Reader::Unknown);
    match roster::bind(app, &asked, &reader).await {
        Ok(answer) => shown(&answer),
        Err(refused) => {
            let (status, body) = refused.answered();
            ToolAnswer::said(1, format!("clarp-admin: HTTP {status}: {body}"))
        }
    }
}

// ---- what an agent does for itself and its own helpers (#795) -------------------------------

/// The agent a call acts as: the one whose turn it carries (`CLARP_PROVIDER_TURN`, which a job
/// the turn started keeps), verified by the Host's own signature. Nothing the caller writes is
/// taken for it. Refused, in words that say what to do, where the call carries no turn that
/// names an agent.
async fn acting_as(
    app: &App,
    call: &ToolCall,
    command: &str,
) -> Result<Option<std::sync::Arc<crate::fleet::Member>>, ToolAnswer> {
    let token = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(|token| token.trim())
        .filter(|token| !token.is_empty());
    let found = match token {
        Some(token) => crate::turn_identity::caller(app, token).await,
        None => Ok(None),
    };
    match found {
        Ok(Some(member)) => Ok(Some(member)),
        Ok(None) => {
            eprintln!(
                "clarp-host: clarp-admin {command}: unattributed invocation (no verified turn)"
            );
            Ok(None)
        }
        Err(why) => Err(ToolAnswer::said(
            1,
            format!("clarp-admin {command}: {}", why.0),
        )),
    }
}

/// Resolves the target agent for `session`, logging the acting agent for auditability while
/// preserving bound-privacy protections for explicitly bound own-provider agents.
fn target_agent(
    app: &App,
    actor: Option<&crate::fleet::Member>,
    session: &str,
    command: &str,
) -> Result<std::sync::Arc<crate::fleet::Member>, ToolAnswer> {
    let directory = app.fleet.directory();
    let Some(target) = directory.by_session(session.trim()).cloned() else {
        return Err(ToolAnswer::said(
            1,
            format!("clarp-admin {command}: no such agent: {session}. Nothing was done."),
        ));
    };
    let reader = match actor {
        Some(member) => crate::bound_privacy::Reader::agent(&member.record),
        None => crate::bound_privacy::Reader::Unknown,
    };
    if !crate::bound_privacy::may_read(&reader, &target.record) {
        return Err(ToolAnswer::said(
            4,
            format!(
                "clarp-admin {command}: {} is bound to its own provider and cannot be modified by this caller.",
                target.record.persona
            ),
        ));
    }
    let who = actor.map_or("unattributed", |m| m.record.session.as_str());
    eprintln!(
        "clarp-host: clarp-admin {command}: {who} acting on {}",
        target.record.session
    );
    Ok(target)
}

/// `clarp-admin persona create NAME [--voice-id V] [--personality P] [--avatar-symbol S]
/// [--no-picture]`: a contact is made, as `POST /personas` makes one, from an agent's own turn.
/// Its picture comes later from a gallery (`clarp-admin portrait`), or is drawn for it unless
/// `--no-picture`.
pub(super) async fn persona(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    const USAGE: &str = "usage: clarp-admin persona create [-h] [--voice-id VOICE_ID] \
                         [--personality PERSONALITY] [--avatar-symbol AVATAR_SYMBOL] \
                         [--no-picture] name";
    let usage =
        |why: &str| ToolAnswer::said(2, format!("{USAGE}\nclarp-admin persona: error: {why}"));
    let Some((verb, rest)) = args.split_first() else {
        return usage("the following arguments are required: action");
    };
    if verb != "create" {
        return usage(&format!(
            "argument action: invalid choice: '{verb}' (choose from 'create')"
        ));
    }
    let valued = ["--voice-id", "--personality", "--avatar-symbol"];
    let parsed = match parse(rest, &valued, &["--no-picture"], &["name"]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let name = parsed.positional.first().cloned().unwrap_or_default();
    if name.trim().is_empty() {
        return usage("the following arguments are required: name");
    }
    if let Err(refused) = acting_as(app, call, "persona").await {
        return refused;
    }
    let mut asked = serde_json::Map::new();
    asked.insert("name".into(), json!(name));
    for (flag, key) in [
        ("--voice-id", "voice_id"),
        ("--personality", "personality"),
        ("--avatar-symbol", "avatar_symbol"),
    ] {
        if let Some(value) = parsed.option(flag) {
            asked.insert(key.into(), json!(value));
        }
    }
    if parsed.flags.contains("--no-picture") {
        asked.insert("generate_avatar".into(), json!(false));
    }
    match crate::personas::made(app, &asked).await {
        Ok(persona) => shown(&json!({ "persona": persona })),
        Err(refused) => ToolAnswer::said(
            4,
            format!(
                "clarp-admin persona: the Host refused it (HTTP {}): {}",
                refused.status().as_u16(),
                refused.message()
            ),
        ),
    }
}

/// `clarp-admin portrait add --session S --asset ASSET_ID` and `portrait select --session S
/// --portrait PORTRAIT_ID`: an agent keeps a picture it published as a portrait, or wears one it
/// keeps, as `POST /agent-portraits` does it; for itself or one of its own helpers only.
pub(super) async fn portrait(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    const USAGE: &str = "usage: clarp-admin portrait {add,select} [-h] --session SESSION \
                         (--asset ASSET_ID | --portrait PORTRAIT_ID)";
    let usage =
        |why: &str| ToolAnswer::said(2, format!("{USAGE}\nclarp-admin portrait: error: {why}"));
    let Some((verb, rest)) = args.split_first() else {
        return usage("the following arguments are required: action");
    };
    let (action, key, flag) = match verb.as_str() {
        "add" => ("add_media_asset", "asset_id", "--asset"),
        "select" => ("select_primary", "portrait_id", "--portrait"),
        other => {
            return usage(&format!(
                "argument action: invalid choice: '{other}' (choose from 'add', 'select')"
            ));
        }
    };
    let parsed = match parse(rest, &["--session", flag], &[], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let (Some(session), Some(value)) = (
        parsed.option("--session").filter(|s| !s.trim().is_empty()),
        parsed.option(flag).filter(|s| !s.trim().is_empty()),
    ) else {
        return usage(&format!(
            "the following arguments are required: --session, {flag}"
        ));
    };
    let actor = match acting_as(app, call, "portrait").await {
        Ok(actor) => actor,
        Err(refused) => return refused,
    };
    let target = match target_agent(app, actor.as_deref(), session, "portrait") {
        Ok(target) => target,
        Err(refused) => return refused,
    };
    let mut said = json!({ "action": action, "session": target.record.session });
    said[key] = json!(value);
    match crate::personas::portraits_changed(app, &said).await {
        Ok(answer) => shown(&answer),
        Err(refused) => ToolAnswer::said(
            4,
            format!(
                "clarp-admin portrait: the Host refused it (HTTP {}): {}",
                refused.status().as_u16(),
                refused.message()
            ),
        ),
    }
}

/// `clarp-admin agent archive --session S [--restore]`: an agent puts any agent away (or takes
/// it back), as `POST /agent-archive` does it, from its own verified turn, which says who did
/// it: the agent keeps that as `archived_by` while it is away, and the Host's log names it.
async fn agent_archive(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let usage = |why: &str| {
        ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin agent archive [-h] --session SESSION [--restore]\n\
                 clarp-admin agent archive: error: {why}"
            ),
        )
    };
    let parsed = match parse(args, &["--session"], &["--restore"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => return usage(&why),
    };
    let Some(session) = parsed.option("--session").filter(|s| !s.trim().is_empty()) else {
        return usage("the following arguments are required: --session");
    };
    let actor = match acting_as(app, call, "agent archive").await {
        Ok(actor) => actor,
        Err(refused) => return refused,
    };
    let Some(target) = app.fleet.directory().by_session(session.trim()).cloned() else {
        return ToolAnswer::said(
            1,
            format!("clarp-admin agent archive: no such agent: {session}. Nothing was done."),
        );
    };
    let archived = !parsed.flags.contains("--restore");
    let by = match actor {
        Some(actor) => {
            crate::fleet::ArchivedBy::agent(&actor.record.session, &actor.record.agent_id)
        }
        None => crate::fleet::ArchivedBy::agent("unattributed", ""),
    };
    match roster::put_away(app, &target.record.session, archived, by).await {
        Ok(answer) => shown(&answer),
        Err(refused) => {
            let (status, body) = refused.answered();
            ToolAnswer::said(1, format!("clarp-admin: HTTP {status}: {body}"))
        }
    }
}

/// `clarp-admin agent ...`: what an agent does about other agents.
pub(super) async fn agent(app: &App, call: &ToolCall, args: &[String], owner_token: bool) -> ToolAnswer {
    match args.split_first() {
        Some((command, rest)) if command == "create" => agent_create(app, call, rest).await,
        Some((command, rest)) if command == "helper-state" => agent_helper_state(app, rest).await,
        Some((command, rest)) if command == "fork" => agent_fork(app, call, rest).await,
        Some((command, rest)) if command == "transit" => agent_transit(app, rest).await,
        Some((command, rest)) if command == "archive" => agent_archive(app, call, rest).await,
        Some((command, rest)) if command == "provider" => {
            agent_provider(app, call, rest, owner_token).await
        }
        Some((command, _)) => not_here(&format!("agent {command}")),
        None => ToolAnswer::said(
            2,
            "usage: clarp-admin agent {archive,create,fork,helper-state,provider,transit} ...",
        ),
    }
}
