//! Codex native rollout writer and SQLite thread-index registration.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{
    Failed, Place, Role, Said, Writer, Written, iso, lines, spoken, stamp, title, uuid7, write_new,
};

// ---- Codex ----------------------------------------------------------------------------------

/// Codex keeps a session as a rollout, `<home>/sessions/<y>/<m>/<d>/rollout-<moment>-<id>.jsonl`,
/// and indexes it in its state database (`state_<n>.sqlite`, table `threads`).
pub struct CodexWriter;

/// The columns of Codex's index of threads that this Host fills. Codex adds columns from
/// version to version: one it requires and this Host does not know refuses the write.
const CODEX_COLUMNS: &[&str] = &[
    "id",
    "rollout_path",
    "created_at",
    "updated_at",
    "source",
    "model_provider",
    "cwd",
    "title",
    "sandbox_policy",
    "approval_mode",
    "has_user_event",
    "cli_version",
    "first_user_message",
    "preview",
    "model",
    "originator",
];

impl CodexWriter {
    /// The rollout of a thread `thread` that holds `said`.
    pub fn rows(said: &[Said], place: &Place, thread: &str) -> Vec<Value> {
        let now = iso(place.now_ms);
        let mut rows = vec![json!({
            "timestamp": now,
            "type": "session_meta",
            "payload": {
                "id": thread,
                "session_id": thread,
                "timestamp": now,
                "cwd": place.cwd,
                "originator": "clarp",
                "cli_version": place.tool_version.clone().unwrap_or_default(),
                "source": "exec",
                "model_provider": "openai",
            },
        })];
        let mut calls = 0usize;
        for one in spoken(said) {
            let part = match one.role {
                Role::User => "input_text",
                Role::Assistant => "output_text",
            };
            let item = |payload: Value| json!({"timestamp": iso(one.at_ms), "type": "response_item", "payload": payload});
            if !one.text.trim().is_empty() {
                rows.push(item(json!({
                    "type": "message",
                    "role": one.role.name(),
                    "content": [{"type": part, "text": one.text}],
                })));
            }
            // The tools an answer used, each a call and its output under the same id, as
            // Codex writes a function the model called.
            for used in &one.tools {
                calls += 1;
                let call = used.call_id(calls);
                rows.push(item(json!({
                    "type": "function_call", "name": used.tool_name(),
                    "arguments": used.input_object().to_string(), "call_id": call,
                })));
                rows.push(item(json!({
                    "type": "function_call_output", "call_id": call, "output": used.result(),
                })));
            }
        }
        rows
    }

    /// Codex's index: the state database of the highest number in its home, if it has one.
    pub fn index(home: &Path) -> Option<PathBuf> {
        let entries = std::fs::read_dir(home).ok()?;
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let number = name.strip_prefix("state_")?.strip_suffix(".sqlite")?;
                Some((number.parse::<u32>().ok()?, entry.path()))
            })
            .max_by_key(|(number, _)| *number)
            .map(|(_, path)| path)
    }

    fn register(
        index: &Path,
        thread: &str,
        rollout: &Path,
        said: &[Said],
        place: &Place,
    ) -> Result<(), Failed> {
        let fail = |why: rusqlite::Error| Failed::Register(format!("codex index: {why}"));
        let db = rusqlite::Connection::open(index).map_err(fail)?;
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(fail)?;
        // (name, required without a default)
        let mut columns: Vec<(String, bool)> = Vec::new();
        {
            let mut asked = db
                .prepare("SELECT name, \"notnull\", dflt_value FROM pragma_table_info('threads')")
                .map_err(fail)?;
            let mut found = asked.query([]).map_err(fail)?;
            while let Some(row) = found.next().map_err(fail)? {
                let name: String = row.get(0).map_err(fail)?;
                let not_null: i64 = row.get(1).map_err(fail)?;
                let default: Option<String> = row.get(2).map_err(fail)?;
                columns.push((name, not_null != 0 && default.is_none()));
            }
        }
        if columns.is_empty() {
            return Err(Failed::Register(
                "codex index has no table of threads".to_string(),
            ));
        }
        if let Some((name, _)) = columns.iter().find(|(name, required)| {
            *required && name != "id" && !CODEX_COLUMNS.contains(&name.as_str())
        }) {
            return Err(Failed::Register(format!(
                "codex index requires a column this Host does not know: {name}"
            )));
        }
        let seconds = place.now_ms.div_euclid(1000);
        let first = title(said, 120);
        let value = |name: &str| -> rusqlite::types::Value {
            use rusqlite::types::Value as V;
            match name {
                "id" => V::Text(thread.to_string()),
                "rollout_path" => V::Text(rollout.display().to_string()),
                "created_at" | "updated_at" => V::Integer(seconds),
                "source" => V::Text("exec".into()),
                "model_provider" => V::Text("openai".into()),
                "cwd" => V::Text(place.cwd.clone()),
                "title" | "first_user_message" | "preview" => V::Text(first.clone()),
                "sandbox_policy" => V::Text(r#"{"type":"disabled"}"#.into()),
                "approval_mode" => V::Text("never".into()),
                "has_user_event" => V::Integer(1),
                "cli_version" => V::Text(place.tool_version.clone().unwrap_or_default()),
                "model" => place.model.clone().map_or(V::Null, V::Text),
                "originator" => V::Text("clarp".into()),
                _ => V::Null,
            }
        };
        let present: Vec<&str> = CODEX_COLUMNS
            .iter()
            .copied()
            .filter(|known| columns.iter().any(|(name, _)| name == known))
            .collect();
        let sql = format!(
            "INSERT INTO threads ({}) VALUES ({})",
            present.join(", "),
            (1..=present.len())
                .map(|at| format!("?{at}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let values: Vec<rusqlite::types::Value> = present.iter().map(|name| value(name)).collect();
        db.execute(&sql, rusqlite::params_from_iter(values))
            .map_err(fail)?;
        Ok(())
    }
}

impl Writer for CodexWriter {
    fn backend(&self) -> &'static str {
        "codex"
    }

    fn write(&self, said: &[Said], place: &Place) -> Result<Written, Failed> {
        let thread = uuid7(place.now_ms)?;
        let rows = Self::rows(said, place, &thread);
        // Codex names its rollouts by the moment on the machine's clock.
        let local = stamp(place.now_ms).to_zoned(jiff::tz::TimeZone::system());
        let file = place
            .tool_home
            .join("sessions")
            .join(local.strftime("%Y").to_string())
            .join(local.strftime("%m").to_string())
            .join(local.strftime("%d").to_string())
            .join(format!(
                "rollout-{}-{thread}.jsonl",
                local.strftime("%Y-%m-%dT%H-%M-%S")
            ));
        write_new(&file, &lines(&rows))?;
        let mut written = Written {
            session: thread.clone(),
            carried: spoken(said).count(),
            files: vec![file.clone()],
            dirs: Vec::new(),
            rows: Vec::new(),
        };
        if let Some(index) = Self::index(&place.tool_home) {
            if let Err(failed) = Self::register(&index, &thread, &file, said, place) {
                written.undo();
                return Err(failed);
            }
            written.rows.push((index, thread));
        }
        Ok(written)
    }
}
