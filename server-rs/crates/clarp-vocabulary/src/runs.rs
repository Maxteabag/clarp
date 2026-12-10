//! Vocabulary run audit records, bounded descending ID indices, engine/model parsing,
//! pack summary projection, stream run audit building, and git workspace metadata parsing.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const PAGE_SIZE: usize = 200;
pub const RECENT_SPOKEN_LIMIT: usize = 3;
pub const DEFAULT_RUNS_LIMIT: i128 = 20;
pub const WORKSPACE_MAX_PATHS: usize = 3_000;
pub const WORKSPACE_MAX_BRANCHES: usize = 30;

/// One persisted vocabulary compilation & transcription audit record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub session: String,
    pub trace: String,
    pub agent: String,
    pub profile: Option<String>,
    pub provider: String,
    pub model: String,
    pub audit: Value,
    pub transcript: String,
    pub latency: i64,
    pub now: i64,
}

impl Run {
    /// Projects a stored run record into the public `/vocab/runs` / `/vocab/run` JSON wire shape.
    pub fn row(&self, id: i64) -> Value {
        let mut row = json!({
            "run_id": id,
            "session": self.session,
            "provider": self.provider,
            "model": self.model,
            "transcript": self.transcript,
            "created_at": self.now,
        });
        for key in [
            "unit", "capacity", "used", "form", "payload", "included", "dropped",
        ] {
            row[key] = self.audit[key].clone();
        }
        if let Some(stt) = self.audit.get("stt") {
            row["stt"] = stt.clone();
        }
        row
    }
}

/// Bounded per-session run ID index keeping both the newest page and recent spoken turns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIndex {
    pub newest: Vec<i64>,
    /// Speech remains useful even after a full page of silent turns.
    pub spoken: Vec<i64>,
}

/// Inserts `id` in strictly descending order (deduplicated) and truncates to `limit`.
pub fn remember_id(ids: &mut Vec<i64>, id: i64, limit: usize) {
    let at = ids.partition_point(|previous| *previous > id);
    if at < limit && ids.get(at) != Some(&id) {
        ids.insert(at, id);
        ids.truncate(limit);
    }
}

/// Clamps a requested `/vocab/runs?limit=` value to `1..=PAGE_SIZE`.
pub fn clamp_runs_limit(requested: Option<i128>) -> usize {
    requested
        .unwrap_or(DEFAULT_RUNS_LIMIT)
        .clamp(1, PAGE_SIZE as i128) as usize
}

/// Splits a selected transcription engine specifier (`"provider:model"`, `"local"`, or empty)
/// into `(provider, model)` with `whisper_model` as the local fallback.
pub fn select_provider_model<'a>(selected: &'a str, whisper_model: &'a str) -> (&'a str, &'a str) {
    match selected.trim() {
        "" | "local" | "server-default" => ("faster-whisper", whisper_model),
        other => other.split_once(':').unwrap_or((other, "")),
    }
}

/// Aggregates per-pack `included` and `dropped` counts in first-appearance order.
pub fn summarize_pack_totals(audit: &Value) -> Vec<Value> {
    let mut totals = Map::new();
    for key in ["included", "dropped"] {
        for item in audit[key].as_array().into_iter().flatten() {
            let name = item["pack"].as_str().unwrap_or("");
            let entry = totals
                .entry(name)
                .or_insert_with(|| json!({ "pack": name, "included": 0, "dropped": 0 }));
            entry[key] = json!(entry[key].as_u64().unwrap_or(0) + 1);
        }
    }
    totals.into_values().collect()
}

/// Builds the audit JSON object for a live speech-stream run.
pub fn build_stream_run_audit(keyterms: &[String], capacity: u32) -> Value {
    json!({
        "payload": keyterms.join(", "),
        "form": "terms",
        "unit": "terms",
        "capacity": capacity,
        "used": keyterms.len(),
        "rarity_floor": 0.0,
        "dropped": [],
        "included": keyterms
            .iter()
            .map(|t| json!({ "text": t, "pack": "stream", "rarity": 0.5 }))
            .collect::<Vec<_>>(),
    })
}

/// Parses NUL-delimited `git ls-files -z` output, capped at [`WORKSPACE_MAX_PATHS`].
pub fn parse_git_paths(raw: &str) -> Vec<String> {
    raw.split('\0')
        .take(WORKSPACE_MAX_PATHS)
        .map(str::to_string)
        .collect()
}

/// Parses `git branch -a --format=%(refname:short)` output into deduplicated short names.
pub fn parse_git_branches(raw: &str) -> Vec<String> {
    let mut branches = Vec::new();
    for line in raw
        .lines()
        .filter(|s| !s.trim().is_empty())
        .take(WORKSPACE_MAX_BRANCHES)
        .filter(|s| !s.contains("HEAD"))
    {
        let name = line
            .trim()
            .trim_start_matches(['*', ' '])
            .replace("remotes/origin/", "");
        if !branches.contains(&name) {
            branches.push(name);
        }
    }
    branches
}

/// Parses newline-delimited `git log --format=%s` output into non-empty commit subjects.
pub fn parse_git_subjects(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .collect()
}
