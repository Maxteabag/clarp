//! OpenCode export-format session writer and bounded import runner.

use std::path::Path;

use serde_json::{Value, json};

use super::{
    Failed, Place, Role, Said, Writer, Written, random, spoken, title, uuid4, write_new,
};

// ---- OpenCode -------------------------------------------------------------------------------

/// OpenCode keeps its sessions in a database of its own. Nothing here writes it: a session is
/// handed to OpenCode's own `opencode import <file>`, in the shape `opencode export` writes.
pub struct OpenCodeWriter;

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// An OpenCode id: its prefix, twelve hex signs of the moment (so ids sort), fourteen random
/// signs.
pub fn opencode_id(prefix: &str, ms: i64, seq: u64) -> Result<String, Failed> {
    let moment = (u64::try_from(ms.max(0))
        .unwrap_or(0)
        .wrapping_mul(4096)
        .wrapping_add(seq))
        & 0xFFFF_FFFF_FFFF;
    let tail: String = random(14)?
        .iter()
        .map(|byte| char::from(BASE62[usize::from(*byte) % 62]))
        .collect();
    Ok(format!("{prefix}_{moment:012x}{tail}"))
}

impl OpenCodeWriter {
    /// The session `session` as `opencode export` writes one.
    pub fn export(said: &[Said], place: &Place, session: &str) -> Result<Value, Failed> {
        let mut messages = Vec::new();
        // The user's message an answer answers: OpenCode's import refuses an answer without
        // one (`parentID`), as every answer of a real export has.
        let mut asked: Option<String> = None;
        for (index, one) in spoken(said).enumerate() {
            if one.role == Role::Assistant && asked.is_none() {
                // An answer before anything was asked has nothing to answer, in OpenCode.
                continue;
            }
            let seq = u64::try_from(index).unwrap_or(0) * 256; // room for its parts
            let message = opencode_id("msg", one.at_ms, seq)?;
            let mut info = json!({
                "id": message, "sessionID": session, "role": one.role.name(), "agent": "build",
            });
            match one.role {
                Role::Assistant => {
                    info["parentID"] = json!(asked);
                    info["time"] = json!({"created": one.at_ms, "completed": one.at_ms});
                    info["mode"] = json!("build");
                    info["path"] = json!({"cwd": place.cwd, "root": place.cwd});
                    info["cost"] = json!(0);
                    info["tokens"] = json!({"input": 0, "output": 0, "reasoning": 0,
                                            "cache": {"read": 0, "write": 0}});
                    info["modelID"] = json!("imported");
                    info["providerID"] = json!("clarp");
                    info["finish"] = json!("stop");
                }
                Role::User => {
                    asked = Some(message.clone());
                    info["time"] = json!({"created": one.at_ms});
                    info["summary"] = json!({"diffs": []});
                    info["model"] = json!({"providerID": "clarp", "modelID": "imported"});
                }
            }
            let mut parts = Vec::new();
            if !one.text.trim().is_empty() {
                parts.push(json!({
                    "id": opencode_id("prt", one.at_ms, seq + 1)?,
                    "sessionID": session, "messageID": message, "type": "text", "text": one.text,
                }));
            }
            // The tools an answer used, each a part of it as OpenCode keeps a tool's use: the
            // call's id, the tool, and its state when it ended.
            for (at, used) in one.tools.iter().enumerate() {
                let part = u64::try_from(at).unwrap_or(0) + 2;
                let state = if used.failed || used.output.is_none() {
                    json!({"status": "error", "input": used.input_object(), "error": used.result(),
                           "time": {"start": one.at_ms, "end": one.at_ms}})
                } else {
                    json!({"status": "completed", "input": used.input_object(),
                           "output": used.result(), "title": used.name, "metadata": {},
                           "time": {"start": one.at_ms, "end": one.at_ms}})
                };
                parts.push(json!({
                    "id": opencode_id("prt", one.at_ms, seq + part)?,
                    "sessionID": session, "messageID": message, "type": "tool",
                    "callID": used.call_id(at + 1), "tool": used.tool_name(), "state": state,
                }));
            }
            messages.push(json!({"info": info, "parts": parts}));
        }
        let started = said.first().map_or(place.now_ms, |one| one.at_ms);
        let slug: String = session
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        Ok(json!({
            "info": {
                "id": session, "slug": format!("clarp-{}", slug.to_ascii_lowercase()),
                "projectID": "global", "directory": place.cwd, "title": title(said, 80),
                "version": "clarp", "summary": {"additions": 0, "deletions": 0, "files": 0},
                "time": {"created": started, "updated": place.now_ms},
            },
            "messages": messages,
        }))
    }
}

impl Writer for OpenCodeWriter {
    fn backend(&self) -> &'static str {
        "opencode"
    }

    fn write(&self, said: &[Said], place: &Place) -> Result<Written, Failed> {
        let program = place
            .program
            .clone()
            .ok_or_else(|| Failed::Register("opencode is not installed".to_string()))?;
        let session = opencode_id("ses", place.now_ms, 0)?;
        let export = Self::export(said, place, &session)?;
        let carried = export["messages"].as_array().map_or(0, Vec::len);
        let file = std::env::temp_dir().join(format!("clarp-carry-{}.json", uuid4()?));
        let body = serde_json::to_vec(&export).map_err(|why| Failed::Translate(why.to_string()))?;
        write_new(&file, &body)?;
        std::fs::create_dir_all(&place.tool_home)
            .map_err(|why| Failed::Register(format!("{}: {why}", place.tool_home.display())))?;
        let ran = run_bounded(
            clarp_child::command(&program)
                .arg("import")
                .arg(&file)
                // Into the agent's own database, where its turns find the session.
                .env(
                    crate::opencode_store::DB_ENV,
                    place.tool_home.join("opencode.db"),
                )
                .current_dir(if Path::new(&place.cwd).is_dir() {
                    place.cwd.as_str()
                } else {
                    "/"
                }),
            IMPORT_MOST,
        );
        let _ = std::fs::remove_file(&file);
        match ran {
            Ok(done) if done.status.success() => Ok(Written {
                session,
                carried,
                files: Vec::new(),
                dirs: Vec::new(),
                rows: Vec::new(),
            }),
            Ok(done) => {
                let said = String::from_utf8_lossy(&done.stderr);
                let line = said
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("");
                Err(Failed::Register(format!(
                    "opencode import ended with {}: {}",
                    done.status,
                    line.chars().take(300).collect::<String>()
                )))
            }
            Err(why) => Err(Failed::Register(format!("opencode import: {why}"))),
        }
    }
}

/// How long OpenCode's import may take.
const IMPORT_MOST: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs a program with nothing on its input and nothing kept of its output but its errors, and
/// ends it when it takes longer than `most`.
fn run_bounded(
    command: &mut std::process::Command,
    most: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let until = std::time::Instant::now() + most;
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if std::time::Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("took longer than {} s", most.as_secs()),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
