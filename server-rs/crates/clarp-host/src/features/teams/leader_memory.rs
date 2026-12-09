//! `clarp-admin leader-decision`: a team leader's decision memory, asked from a running turn,
//! and the leader's brief with the owner's user-values document. The memory itself is
//! `clarp_teams::leader_memory`.

use std::path::{Path, PathBuf};

use clarp_kernel::leader_memory as rules;

use crate::{
    edge::App,
    tools::{ToolAnswer, ToolCall},
    turn_identity,
};

fn expand(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        return crate::config::home().join(rest);
    }
    PathBuf::from(path)
}

fn config_dir() -> PathBuf {
    let home = crate::config::home();
    if cfg!(target_os = "macos") {
        return home.join("Library/Application Support/Clarp");
    }
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(|s| expand(s.trim()))
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("clarp")
}

fn read_first(paths: impl IntoIterator<Item = PathBuf>) -> std::io::Result<Option<String>> {
    for path in paths {
        match std::fs::read_to_string(path) {
            Ok(text) => return Ok(Some(text)),
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => {}
            Err(why) => return Err(why),
        }
    }
    Ok(None)
}

/// The Host's file is a read-only input. Promoted facts live in the database, even
/// where the document has a manually curated copy of the same facts.
pub(crate) fn context(session: &str) -> String {
    let named = std::env::var("CLARP_USER_VALUES_DOC")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let example = |base: &Path| base.join("docs/user-values.example.md");
    let cwd = std::env::current_dir().ok().map(|base| example(&base));
    let installed = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(example));
    let paths = named
        .iter()
        .map(|name| expand(name.trim()))
        .chain([config_dir().join("user-values.md")])
        .chain(cwd)
        .chain(installed);
    let contents = match read_first(paths) {
        Ok(Some(text)) => text,
        Ok(None) => include_str!("user-values.example.md").to_owned(),
        Err(_) => {
            eprintln!("clarp-host: leader user-values document could not be read");
            String::new()
        }
    };
    rules::instruction(session, &contents)
}

pub(crate) async fn run(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let denied = || ToolAnswer::said(1, clarp_teams::leader_memory::DENIED);
    let Some(token) = call.env.get(turn_identity::TURN_ENV) else {
        return denied();
    };
    let (agent, turn) = match turn_identity::claim(app, token).await {
        Ok(Some(claim)) => claim,
        Ok(None) => return denied(),
        Err(why) => return ToolAnswer::said(1, why.0),
    };
    let directory = app.fleet.directory();
    let Some(member) = directory.by_id(&agent) else {
        return denied();
    };
    if member.record.archived_at_ms.is_some()
        || member.record.is_janitor
        || member.agent.require_here().is_err()
    {
        return denied();
    }
    match member.agent.running_trace(turn).await {
        Ok(Some(_)) => {}
        Ok(None) => return denied(),
        Err(why) => return ToolAnswer::said(1, why.0),
    }
    let desk = app.teams.clone();
    let args = args.to_vec();
    let at = app.clock.now_ms();
    match tokio::task::spawn_blocking(move || desk.memory(&agent, &args, at)).await {
        Ok(Ok(output)) => ToolAnswer::printed(0, output),
        Ok(Err((exit, why))) => ToolAnswer::said(exit, why),
        Err(_) => ToolAnswer::said(1, "leader-decision: team store unavailable"),
    }
}

