use std::io;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clarp_acp::agy::{self as shared, Failure, Kind, steer};
use clarp_acp::client::Ended;
use clarp_acp::{code, schema};
use serde_json::{Value, json};

use super::{Outcome, emit, said};

/// Fail-closed pre-flight check in the driver before spawning `agy` for a bound profile:
/// ensures the profile directory and (for ADC) project, location, and valid JSON credentials
/// file are present so `agy` can never fall back to personal `~/.gemini` or keyring auth.
pub(super) fn verify_bound(bound: &shared::BoundProfile) -> std::result::Result<(), String> {
    let refused = |why: String| Err(format!("provider_mismatch: {why}"));
    let home = Path::new(&bound.home);
    if !home.is_absolute() || !home.is_dir() {
        return refused(format!(
            "the agent's Antigravity profile directory does not exist ({})",
            home.display()
        ));
    }
    if let shared::BoundAuth::Adc {
        gcp_project,
        gcp_location,
        credentials_file,
    } = &bound.auth
    {
        if gcp_project.trim().is_empty() {
            return refused(
                "the agent's Antigravity bound profile is missing gcp_project".to_string(),
            );
        }
        if gcp_location.trim().is_empty() {
            return refused(
                "the agent's Antigravity bound profile is missing gcp_location".to_string(),
            );
        }
        let cred = Path::new(credentials_file);
        let raw = match std::fs::read_to_string(cred) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return refused(format!(
                    "the agent's Antigravity credentials_file does not exist ({})",
                    cred.display()
                ));
            }
            Err(error) => {
                return refused(format!(
                    "the agent's Antigravity credentials_file could not be read ({}): {error}",
                    cred.display()
                ));
            }
        };
        let parsed = serde_json::from_str::<Value>(&raw);
        if !matches!(parsed, Ok(Value::Object(_))) {
            return refused(format!(
                "the agent's Antigravity credentials_file is not valid JSON ({})",
                cred.display()
            ));
        }
    }
    Ok(())
}

/// The content of the prompt: the text, then each file that goes as more than its path.
pub(super) fn prompt_blocks(
    attachments: &[String],
    text: &str,
    capabilities: &Value,
) -> io::Result<Vec<Value>> {
    let mut blocks = vec![schema::text_block(text)];
    let mut carried = 0u64;
    for path in attachments.iter().take(shared::ATTACHED_COUNT_MOST) {
        let path = PathBuf::from(path);
        let refused = |why: &str| emit(&said("not_attached", json!({"path": path, "why": why})));
        let Some((kind, mime)) = shared::kind_of(&path) else {
            refused("kind")?;
            continue;
        };
        let size = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => {
                refused("missing")?;
                continue;
            }
        };
        let (allowed, most) = match kind {
            Kind::Image => (capabilities["image"] == true, shared::IMAGE_MOST),
            Kind::Audio => (capabilities["audio"] == true, shared::AUDIO_MOST),
            // A link is what every agent of the protocol takes.
            Kind::Link => (true, u64::MAX),
        };
        if !allowed {
            refused("not taken")?;
            continue;
        }
        if size > most || (kind != Kind::Link && carried + size > shared::ATTACHED_MOST) {
            refused("too large")?;
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file")
            .to_string();
        let block = match kind {
            Kind::Link => {
                schema::resource_link(&format!("file://{}", path.display()), &name, mime, size)
            }
            Kind::Image => {
                carried += size;
                schema::image_block(mime, STANDARD.encode(std::fs::read(&path)?))
            }
            Kind::Audio => {
                carried += size;
                schema::audio_block(mime, STANDARD.encode(std::fs::read(&path)?))
            }
        };
        emit(&said(
            "attached",
            json!({"path": path, "as": block["type"]}),
        ))?;
        blocks.push(block);
    }
    Ok(blocks)
}

/// The conversation the turn is bound to, with the name of the turn's own message where the
/// order gives one (an older Host's order gives none).
pub(super) fn bound(session: &str, resumed: bool, uuid: &str) -> Value {
    let mut line = said("bound", json!({"session": session, "resumed": resumed}));
    if !uuid.trim().is_empty() {
        line["uuid"] = json!(uuid.trim());
    }
    line
}

/// Writes the mark of a conversation Antigravity can no longer continue. For a bound profile,
/// marks stay inside the isolated profile directory rather than the machine's shared state.
pub(super) fn mark_poisoned(session: &str, bound: Option<&shared::BoundProfile>) {
    let dir = match bound {
        Some(bound) => Some(shared::bound_poisoned_dir(Path::new(&bound.home))),
        None => shared::poisoned_dir(),
    };
    if let Some(dir) = dir
        && let Some(mark) = shared::poisoned_mark(&dir, session)
    {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(mark, b"");
    }
}

/// Prints a failure the way the interpreter reads it. A failure of a prompt names the message
/// whose prompt it was (`uuid`); one before the prompt names none: it is the turn's own.
pub(super) fn failed(stage: &str, error: &Value) -> io::Result<Outcome> {
    failed_for(stage, error, "")
}

pub(super) fn failed_for(stage: &str, error: &Value, uuid: &str) -> io::Result<Outcome> {
    let text = shared::error_text(error);
    let mut line = said(
        "failed",
        json!({"stage": stage, "error": error, "text": text}),
    );
    if !uuid.is_empty() {
        line["uuid"] = json!(uuid);
    }
    emit(&line)?;
    Ok(Outcome::Failed(text))
}


/// The read of a message: the one place it is printed. When it is printed is the prompts'
/// rule ([`prompts`]): once Antigravity has taken the message, before anything it says of it.
pub(super) fn read_out(uuid: &str) -> io::Result<()> {
    emit(&steer::read_line(uuid))
}

/// The turn ends before its answer: why, as the interpreter reads it.
pub(super) fn early(stage: &str, how: Ended) -> io::Result<Outcome> {
    early_for(stage, how, "")
}

pub(super) fn early_for(stage: &str, how: Ended, uuid: &str) -> io::Result<Outcome> {
    let text = match how {
        // The Host's lines never end a wait of the setup's, which keeps them for the prompt.
        Ended::Closed | Ended::Owner(_) | Ended::Woken => "Antigravity ended before it answered",
        Ended::Silent => "Antigravity stopped answering",
        Ended::Interrupted => return Ok(Outcome::Stopped),
    };
    let mut line = said(
        "failed",
        json!({"stage": stage, "text": text, "silent": how == Ended::Silent}),
    );
    if !uuid.is_empty() {
        line["uuid"] = json!(uuid);
    }
    emit(&line)?;
    Ok(Outcome::Failed(text.to_string()))
}

/// Whether an error says the conversation is not there.
pub(super) fn gone(error: &Value) -> bool {
    error["code"] == code::NOT_FOUND
        || shared::classify(&shared::error_text(error)) == Failure::Unknown
}
