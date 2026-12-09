//! Grok native session directory writer.

use serde_json::{Value, json};

use super::{
    Failed, Place, Role, Said, Writer, Written, iso, lines, spoken, title, uuid7, with_quoted,
    write_new,
};

// ---- Grok -----------------------------------------------------------------------------------

/// Grok keeps a session as a directory, `<home>/sessions/<the cwd, URL-encoded>/<id>/`, with
/// its chat history and a summary it indexes sessions by, and resumes it by its id from that
/// directory (`grok --resume <id>`).
pub struct GrokWriter;

/// A path as Grok names its directory: every byte but letters, digits and `_.-~` encoded.
pub fn url_encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl GrokWriter {
    /// The model Grok's summary names: the agent's, else that of the newest session Grok
    /// keeps, else the first the Host knows of Grok. Grok refuses a session whose summary
    /// names none ("Session does not exist").
    fn model(place: &Place) -> String {
        if let Some(model) = place.model.clone().filter(|model| !model.is_empty()) {
            return model;
        }
        let mut newest: Option<(String, String)> = None;
        let sessions = place.tool_home.join("sessions");
        for dir in std::fs::read_dir(&sessions).into_iter().flatten().flatten() {
            for session in std::fs::read_dir(dir.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let Ok(text) = std::fs::read_to_string(session.path().join("summary.json")) else {
                    continue;
                };
                let Ok(summary) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let (Some(model), at) = (
                    summary["current_model_id"]
                        .as_str()
                        .filter(|m| !m.is_empty()),
                    summary["last_active_at"].as_str().unwrap_or_default(),
                ) else {
                    continue;
                };
                if newest.as_ref().is_none_or(|(when, _)| at > when.as_str()) {
                    newest = Some((at.to_string(), model.to_string()));
                }
            }
        }
        newest.map(|(_, model)| model).unwrap_or_else(|| {
            crate::catalogue::declared("grok")["models"][0]["id"]
                .as_str()
                .unwrap_or("grok-build")
                .to_string()
        })
    }

    /// The rows of Grok's chat history for `said`, and how many prompts it holds.
    pub fn rows(said: &[Said]) -> (Vec<Value>, usize) {
        let mut rows = Vec::new();
        let mut prompts = 0usize;
        for one in spoken(said) {
            match one.role {
                Role::User => {
                    rows.push(json!({
                        "type": "user",
                        "prompt_index": prompts,
                        "content": [{"type": "text", "text": format!("<user_query>\n{}\n</user_query>", one.text)}],
                    }));
                    prompts += 1;
                }
                // Grok's history has no form of its own for a tool's use that this Host
                // knows to be safe: they come as quoted blocks after the answer's text.
                Role::Assistant => {
                    rows.push(json!({"type": "assistant", "content": with_quoted(one)}));
                }
            }
        }
        (rows, prompts)
    }
}

impl Writer for GrokWriter {
    fn backend(&self) -> &'static str {
        "grok"
    }

    fn write(&self, said: &[Said], place: &Place) -> Result<Written, Failed> {
        let session = uuid7(place.now_ms)?;
        let dir = place
            .tool_home
            .join("sessions")
            .join(url_encoded(&place.cwd))
            .join(&session);
        let (rows, prompts) = Self::rows(said);
        let now = iso(place.now_ms);
        let started = said
            .first()
            .map_or_else(|| now.clone(), |one| iso(one.at_ms));
        let summary = json!({
            "info": {"id": session, "cwd": place.cwd},
            "session_summary": title(said, 80),
            "generated_title": title(said, 80),
            "created_at": started,
            "updated_at": now,
            "last_active_at": now,
            "num_messages": rows.len(),
            "num_chat_messages": rows.len(),
            "next_trace_turn": prompts,
            "chat_format_version": 1,
            "current_model_id": Self::model(place),
            "grok_home": place.tool_home.display().to_string(),
        });
        let mut written = Written {
            session: session.clone(),
            carried: rows.len(),
            files: Vec::new(),
            dirs: vec![dir.clone()],
            rows: Vec::new(),
        };
        let mut put = |name: &str, body: &[u8]| -> Result<(), Failed> {
            let file = dir.join(name);
            write_new(&file, body)?;
            written.files.push(file);
            Ok(())
        };
        let made = put("chat_history.jsonl", &lines(&rows))
            .and_then(|()| {
                let body = serde_json::to_vec_pretty(&summary)
                    .map_err(|why| Failed::Translate(why.to_string()))?;
                put("summary.json", &body)
            })
            .and_then(|()| {
                for name in [
                    "chat_history.jsonl.lock",
                    "rewind_points.jsonl",
                    "rewind_points.jsonl.lock",
                    "summary.json.lock",
                    "updates.jsonl",
                    "updates.jsonl.lock",
                ] {
                    put(name, b"")?;
                }
                Ok(())
            });
        if let Err(failed) = made {
            written.undo();
            return Err(failed);
        }
        Ok(written)
    }
}
