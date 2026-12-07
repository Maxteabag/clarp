//! First-class saved user intentions with accountability lifecycle and live enrichment.
//!
//! Tracked intentions persist durably under `<data_dir>/intentions/items.json`.
//! Automatic capture is opt-in (`intentions.auto_capture`, off by default) and runs as an
//! out-of-band background observer subscribed to committed `transcript-updated` hub events,
//! never on the synchronous `/send` hot path and with zero worker-agent prompt injection.
//! Inline local upload/temp attachment paths are stripped before classification and
//! title synthesis. Trivial reactions, choice replies, status checks, pure Q&A,
//! conceptual discussion, and short answers to an agent's question are rejected.
//!
//! Live Host Goals/Plans enrich a tracked intention when explicitly linked via
//! `linked_plan_id`. Unlinked live goals/plans are NEVER mixed into `items`: they
//! are surfaced separately under `uncaptured_activity` (`source = "projected"`)
//! and can be promoted into saved tracked intentions via `POST /intentions/promote`.
//!
//! Routes:
//! - `GET /intentions` — list tracked `items`, `uncaptured_activity`, and `summary`.
//! - `GET /intentions/{id}` — load a single intention by id.
//! - `PUT /intentions/{id}` — create or update a tracked intention (evidence-gated `done`).
//! - `DELETE /intentions/{id}` — remove a tracked intention.
//! - `POST /intentions/merge` — merge a fragment/duplicate intention into a target intention.
//! - `POST /intentions/promote` — promote an uncaptured live goal/plan into a tracked intention.
//! - `POST /intentions/import` — explicitly import tracked intentions (canonical or register JSON).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_actor::conversation::{Page, Versioned, Which};
use clarp_kernel::conversation::Entry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::artifact_tool::parse;
use crate::edge::{ApiError, App};
use crate::fleet::Member;
use crate::hub::{PreviewKind, Published};
use crate::ids;
use crate::tools::{ToolAnswer, ToolCall};

const ITEMS_FILE: &str = "items.json";

/// Quick follow-up prompts to the same agent within this window attach to the
/// agent's latest still-`captured` intention rather than exploding the list.
pub const FRAGMENT_GROUP_WINDOW_MS: i64 = 180_000;

const EVIDENCE_REQUIRED_MSG: &str = "Cannot mark intention done without attached evidence \
    (commit, PR, build, screenshot, or verification note). Attach evidence or pass \
    force_without_evidence: true for explicit user override.";

static STORE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lock_store() -> MutexGuard<'static, ()> {
    STORE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IntentionEvidence {
    #[serde(default = "default_evidence_kind")]
    pub kind: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub target: String,
}

fn default_evidence_kind() -> String {
    "note".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptEntry {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub timestamp_ms: i64,
    #[serde(default)]
    pub message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusHistoryEntry {
    pub status: String,
    #[serde(default)]
    pub at_ms: i64,
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TrackedIntentionRecord {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_captured_status")]
    pub status: String,
    #[serde(default)]
    pub source_prompts: Vec<String>,
    #[serde(default)]
    pub prompt_entries: Vec<PromptEntry>,
    #[serde(default)]
    pub status_history: Vec<StatusHistoryEntry>,
    #[serde(default)]
    pub owner_session: String,
    #[serde(default)]
    pub owner_name: String,
    #[serde(default)]
    pub worker_sessions: Vec<String>,
    #[serde(default)]
    pub progress: Option<f64>,
    #[serde(default)]
    pub completed_steps: usize,
    #[serde(default)]
    pub total_steps: usize,
    #[serde(default)]
    pub checkpoint: String,
    #[serde(default)]
    pub evidence: Vec<IntentionEvidence>,
    #[serde(default)]
    pub linked_plan_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_captured_status() -> String {
    "captured".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IntentionView {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub status: String,
    pub source: String,
    pub source_prompts: Vec<String>,
    pub prompt_entries: Vec<PromptEntry>,
    pub status_history: Vec<StatusHistoryEntry>,
    pub owner_session: String,
    pub owner_name: String,
    pub worker_sessions: Vec<String>,
    pub live_state: String,
    pub progress: Option<f64>,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub checkpoint: String,
    pub evidence: Vec<IntentionEvidence>,
    pub linked_plan_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct IntentionsSummary {
    pub total: usize,
    pub captured: usize,
    pub triaged: usize,
    pub active: usize,
    pub verify: usize,
    pub blocked: usize,
    pub done: usize,
    pub closed: usize,
    pub in_flight: usize,
    pub attention: usize,
    pub uncaptured_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IntentionsPayload {
    pub items: Vec<IntentionView>,
    pub uncaptured_activity: Vec<IntentionView>,
    pub summary: IntentionsSummary,
    pub updated_at: i64,
}

/// Input captured at Host prompt ingress for potential intention creation/grouping.
#[derive(Debug, Clone, Default)]
pub struct IngressCapture {
    pub text: String,
    pub session: String,
    pub owner_name: String,
    pub message_id: String,
    pub timestamp_ms: i64,
    pub is_human_user: bool,
    pub last_agent_message_was_question: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureOutcome {
    SkippedNonHuman,
    SkippedTrivial,
    SkippedNonActionable,
    Duplicate(String),
    Appended(String),
    Created(String),
}

#[derive(Debug, Deserialize)]
struct RegisterSeedItem {
    id: String,
    title: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    prompts: Vec<String>,
    #[serde(default)]
    evidence_or_next_action: String,
    #[serde(default)]
    owner: String,
}

#[derive(Debug, Deserialize, Default)]
struct UpsertIntentionRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    source_prompts: Option<Vec<String>>,
    #[serde(default)]
    prompt_entries: Option<Vec<PromptEntry>>,
    #[serde(default)]
    owner_session: Option<String>,
    #[serde(default)]
    owner_name: Option<String>,
    #[serde(default)]
    worker_sessions: Option<Vec<String>>,
    #[serde(default)]
    progress: Option<f64>,
    #[serde(default)]
    completed_steps: Option<usize>,
    #[serde(default)]
    total_steps: Option<usize>,
    #[serde(default)]
    checkpoint: Option<String>,
    #[serde(default)]
    evidence: Option<Vec<IntentionEvidence>>,
    #[serde(default)]
    append_evidence: Option<Vec<IntentionEvidence>>,
    #[serde(default)]
    linked_plan_id: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    force_without_evidence: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
struct MergeIntentionsRequest {
    #[serde(default)]
    source_id: String,
    #[serde(default)]
    target_id: String,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct PromoteIntentionRequest {
    #[serde(default)]
    projected_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    owner_session: Option<String>,
    #[serde(default)]
    owner_name: Option<String>,
    #[serde(default)]
    linked_plan_id: Option<String>,
    #[serde(default)]
    source_prompt: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    actor: Option<String>,
}

fn intentions_root(app: &App) -> PathBuf {
    app.config.data_dir.join("intentions")
}

pub fn valid_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 96 {
        return false;
    }
    let first = bytes[0];
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b':' | b'.'))
}

/// Normalize any legacy or alias status string to one of the 7 canonical statuses:
/// `captured`, `triaged`, `active`, `verify`, `blocked`, `done`, `closed`.
pub fn normalize_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "captured" | "open" | "new" | "inbox" => "captured",
        "triaged" | "triage" | "planned" | "assigned" => "triaged",
        "active" | "partial" | "in_progress" | "in-progress" | "running" | "working" => "active",
        "verify" | "verifying" | "review" | "in_review" | "in-review" => "verify",
        "blocked" | "paused" | "failed" | "limited" | "usage_limited" | "budget_limited" => {
            "blocked"
        }
        "done" | "completed" | "complete" | "answered" | "closed_with_evidence" => "done",
        "closed" | "closed_superseded" | "superseded" | "cancelled" | "canceled" | "merged" => {
            "closed"
        }
        _ => "captured",
    }
}

fn status_rank(status: &str) -> u8 {
    match status {
        "blocked" => 0,
        "verify" => 1,
        "active" => 2,
        "triaged" => 3,
        "captured" => 4,
        "done" => 5,
        "closed" => 6,
        _ => 7,
    }
}

fn clamp_progress(val: f64) -> f64 {
    if val.is_nan() {
        0.0
    } else {
        val.clamp(0.0, 1.0)
    }
}

/// Real progress ONLY: never fabricates percentages from status alone.
pub fn compute_progress(
    status: &str,
    completed_steps: usize,
    total_steps: usize,
    explicit_progress: Option<f64>,
    has_evidence: bool,
) -> Option<f64> {
    if total_steps > 0 {
        Some(clamp_progress(completed_steps as f64 / total_steps as f64))
    } else if let Some(explicit) = explicit_progress {
        Some(clamp_progress(explicit))
    } else if status == "done" && has_evidence {
        Some(1.0)
    } else {
        None
    }
}

const MEDIA_ATTACHMENT_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".heic", ".heif", ".bmp", ".tiff", ".tif", ".svg",
    ".mp4", ".mov", ".webm", ".mkv", ".m4a", ".mp3", ".wav", ".ogg", ".opus", ".aac", ".pdf",
];

fn is_local_attachment_path(token: &str) -> bool {
    let stripped = token.trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';'
        )
    });
    let path = stripped.strip_prefix("file://").unwrap_or(stripped);
    if path.len() <= 2 || (!path.starts_with('/') && !path.starts_with("~/")) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if let Some((_, tail)) = lower.split_once("/uploads/")
        && !tail.is_empty()
    {
        return true;
    }
    if lower.starts_with("/tmp/")
        || lower.starts_with("/var/tmp/")
        || lower.starts_with("/private/tmp/")
        || lower.starts_with("/var/folders/")
    {
        return true;
    }
    if (lower.starts_with("/home/") || lower.starts_with("/users/") || lower.starts_with("~/"))
        && MEDIA_ATTACHMENT_EXTENSIONS
            .iter()
            .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    false
}

/// Removes inline local upload / temp / media attachment paths appended by clients
/// (for example `/home/.../.local/share/clarp-host/data/uploads/.../u-...jpg`)
/// while preserving ordinary source-code paths and user prose.
pub fn strip_attachment_paths(text: &str) -> String {
    text.lines()
        .filter_map(|line| {
            let kept: Vec<&str> = line
                .split_whitespace()
                .filter(|token| !is_local_attachment_path(token))
                .collect();
            if kept.is_empty() {
                None
            } else {
                Some(kept.join(" "))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_apostrophes(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '’' | '‘' | 'ʼ' => '\'',
            _ => c,
        })
        .collect()
}

fn tokenize_words(text: &str) -> Vec<String> {
    let normalized = normalize_apostrophes(text);
    let chars: Vec<char> = normalized.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();

    for (idx, &ch) in chars.iter().enumerate() {
        let keep_apostrophe = ch == '\''
            && idx > 0
            && idx + 1 < chars.len()
            && chars[idx - 1].is_alphanumeric()
            && chars[idx + 1].is_alphanumeric();
        if ch.is_alphanumeric() || keep_apostrophe {
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn split_sentences(text: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut current = String::new();
    let mut token_start = 0usize;

    for (idx, &ch) in chars.iter().enumerate() {
        if ch.is_whitespace() {
            token_start = idx + 1;
        }
        let token_prefix: String = chars[token_start..=idx].iter().collect();
        let in_url = token_prefix.starts_with("http://") || token_prefix.starts_with("https://");

        let is_sentence_break = match ch {
            '\n' | ';' | '!' => true,
            '?' => !in_url,
            '.' => {
                !in_url
                    && chars
                        .get(idx + 1)
                        .is_none_or(|next| next.is_whitespace() || matches!(next, '"' | '\'' | ')'))
            }
            _ => false,
        };

        if is_sentence_break {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                sentences.push((trimmed.to_string(), ch == '?'));
            }
            current.clear();
            token_start = idx + 1;
        } else {
            current.push(ch);
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        sentences.push((trimmed.to_string(), false));
    }
    sentences
}

/// Detects whether an agent's most recent reply ended with a question or choice prompt
/// so short user replies can be recognized as answers rather than standalone intentions.
pub fn agent_message_asks_question(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let tail_start = lines.len().saturating_sub(4);
    let tail_lines = &lines[tail_start..];
    for line in tail_lines {
        let stripped = line.trim_end_matches(|c: char| {
            matches!(c, '*' | '_' | '`' | '"' | '\'' | ')' | ']' | ' ')
        });
        if stripped.ends_with('?') {
            return true;
        }
    }
    let tail = normalize_apostrophes(&tail_lines.join(" ")).to_lowercase();
    const CHOICE_CUES: &[&str] = &[
        "which one",
        "which would you",
        "would you like",
        "do you want",
        "should i",
        "shall i",
        "want me to",
        "pick one",
        "choose one",
        "option 1",
        "option a",
        "let me know which",
        "let me know if you want",
        "what do you prefer",
        "which approach",
        "hvilken",
        "vil du at",
        "skal jeg",
        "ønsker du",
        "si ifra hvilken",
    ];
    CHOICE_CUES.iter().any(|cue| tail.contains(cue))
}

fn is_short_choice_pattern(words: &[String]) -> bool {
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    let is_choice_token = |w: &str| {
        matches!(
            w,
            "1" | "2"
                | "3"
                | "4"
                | "5"
                | "a"
                | "b"
                | "c"
                | "d"
                | "e"
                | "one"
                | "two"
                | "three"
                | "first"
                | "second"
                | "third"
                | "last"
                | "første"
                | "andre"
                | "tredje"
        )
    };
    if matches!(
        words[0].as_str(),
        "option" | "choice" | "alternativ" | "number" | "nr"
    ) && words.get(1).is_some_and(|w| is_choice_token(w))
    {
        return words.get(2..).unwrap_or(&[]).iter().all(|w| {
            matches!(
                w.as_str(),
                "please" | "pls" | "thanks" | "takk" | "ok" | "okay"
            )
        });
    }
    if matches!(
        words[0].as_str(),
        "yes" | "yeah" | "yep" | "yup" | "ok" | "okay" | "sure" | "ja"
    ) && words.len() >= 2
    {
        let rest = words[1..].join(" ");
        if matches!(
            rest.as_str(),
            "both"
                | "either"
                | "all"
                | "all of them"
                | "both of them"
                | "do both"
                | "do all"
                | "do it"
                | "do that"
                | "go ahead"
                | "proceed"
                | "continue"
                | "try again"
                | "first"
                | "first one"
                | "second"
                | "second one"
                | "begge"
                | "begge to"
                | "kjør på"
                | "kjor pa"
                | "fortsett"
                | "gjør det"
                | "gjor det"
                | "gjør begge"
                | "please"
                | "takk"
        ) {
            return true;
        }
        if matches!(
            words[1].as_str(),
            "option" | "choice" | "alternativ" | "number" | "nr"
        ) && words.get(2).is_some_and(|w| is_choice_token(w))
        {
            return true;
        }
    }
    false
}

/// Returns true for empty messages, attachment-only messages, emoji/punctuation-only
/// messages, bare control slash commands, and trivial acknowledgements, reactions,
/// or short choice replies that should not spawn or pollute intentions.
pub fn is_trivial_prompt(text: &str) -> bool {
    let stripped = strip_attachment_paths(text);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return true;
    }
    if !trimmed.chars().any(char::is_alphanumeric) {
        return true;
    }
    if trimmed.starts_with('/') && !trimmed.contains(char::is_whitespace) {
        return matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "/compact"
                | "/clear"
                | "/reset"
                | "/status"
                | "/help"
                | "/stop"
                | "/model"
                | "/exit"
                | "/quit"
                | "/new"
                | "/resume"
                | "/login"
                | "/logout"
                | "/usage"
                | "/cost"
        );
    }
    let words = tokenize_words(trimmed);
    if words.is_empty() {
        return true;
    }
    if is_short_choice_pattern(&words) {
        return true;
    }
    let joined = words.join(" ");
    let no_apostrophe = joined.replace('\'', "");
    let is_exact_trivial = |s: &str| {
        matches!(
            s,
            "" | "ok"
                | "okay"
                | "okey"
                | "k"
                | "kk"
                | "y"
                | "yes"
                | "yep"
                | "yup"
                | "yeah"
                | "ya"
                | "sure"
                | "nice"
                | "great"
                | "good"
                | "cool"
                | "fine"
                | "thanks"
                | "thank you"
                | "thx"
                | "ty"
                | "cheers"
                | "ack"
                | "got it"
                | "sounds good"
                | "looks good"
                | "lgtm"
                | "agreed"
                | "perfect"
                | "awesome"
                | "amazing"
                | "brilliant"
                | "sweet"
                | "love it"
                | "alright"
                | "all right"
                | "fair enough"
                | "makes sense"
                | "understood"
                | "i see"
                | "gotcha"
                | "roger"
                | "copy"
                | "true"
                | "right"
                | "correct"
                | "exactly"
                | "indeed"
                | "definitely"
                | "absolutely"
                | "maybe"
                | "perhaps"
                | "not sure"
                | "idk"
                | "i dont know"
                | "no idea"
                | "done"
                | "no"
                | "nope"
                | "nah"
                | "nevermind"
                | "never mind"
                | "nvm"
                | "forget it"
                | "skip"
                | "pass"
                | "cancel"
                | "stop"
                | "wait"
                | "hold on"
                | "one sec"
                | "sec"
                | "moment"
                | "huh"
                | "what"
                | "wat"
                | "wut"
                | "why"
                | "how"
                | "who"
                | "where"
                | "when"
                | "really"
                | "seriously"
                | "wait what"
                | "excuse me"
                | "pardon"
                | "sorry"
                | "oops"
                | "my bad"
                | "hm"
                | "hmm"
                | "hmmm"
                | "uh"
                | "uhh"
                | "um"
                | "umm"
                | "ah"
                | "ahh"
                | "oh"
                | "ohh"
                | "ooh"
                | "aha"
                | "wow"
                | "whoa"
                | "damn"
                | "lol"
                | "lmao"
                | "haha"
                | "hahaha"
                | "hehe"
                | "hi"
                | "hello"
                | "hey"
                | "yo"
                | "sup"
                | "morning"
                | "good morning"
                | "good night"
                | "bye"
                | "gn"
                | "both"
                | "either"
                | "neither"
                | "all"
                | "all of them"
                | "both of them"
                | "none"
                | "none of them"
                | "yes both"
                | "yes do both"
                | "do both"
                | "do all"
                | "do it"
                | "do that"
                | "go"
                | "go ahead"
                | "go for it"
                | "go ahead with both"
                | "proceed"
                | "continue"
                | "keep going"
                | "carry on"
                | "resume"
                | "try again"
                | "retry"
                | "again"
                | "same"
                | "that one"
                | "this one"
                | "the first"
                | "the second"
                | "the third"
                | "the last"
                | "first"
                | "second"
                | "third"
                | "last"
                | "first one"
                | "second one"
                | "third one"
                | "last one"
                | "yes please"
                | "please do"
                | "lets do it"
                | "lets go"
                | "ship it"
                | "send it"
                | "merge it"
                | "run it"
                | "1"
                | "2"
                | "3"
                | "4"
                | "a"
                | "b"
                | "c"
                | "d"
                | "ja"
                | "jepp"
                | "jada"
                | "jo"
                | "nei"
                | "neida"
                | "takk"
                | "tusen takk"
                | "fint"
                | "supert"
                | "topp"
                | "greit"
                | "helt greit"
                | "okidoki"
                | "enig"
                | "bra"
                | "veldig bra"
                | "kjempebra"
                | "perfekt"
                | "kult"
                | "flott"
                | "herlig"
                | "hei"
                | "hallo"
                | "heisann"
                | "morn"
                | "god morgen"
                | "hæ"
                | "hae"
                | "hva"
                | "hvorfor"
                | "hvordan"
                | "begge"
                | "begge to"
                | "begge deler"
                | "alle"
                | "alle sammen"
                | "ingen"
                | "kjør"
                | "kjør på"
                | "kjor pa"
                | "fortsett"
                | "prøv igjen"
                | "prov igjen"
                | "vent"
                | "vent litt"
                | "glem det"
                | "stopp"
                | "den første"
                | "den andre"
                | "første"
                | "andre"
                | "ja takk"
                | "ja kjør på"
                | "ja gjør det"
                | "gjør det"
                | "gjor det"
                | "gjør begge"
                | "skjønner"
                | "forstår"
                | "stemmer"
                | "riktig"
                | "akkurat"
        )
    };
    is_exact_trivial(&joined) || is_exact_trivial(&no_apostrophe)
}

fn words_starts_with(words: &[String], prefix: &[&str]) -> bool {
    words.len() >= prefix.len()
        && words
            .iter()
            .zip(prefix.iter())
            .all(|(w, p)| w.as_str() == *p)
}

fn words_contains_phrase(words: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || words.len() < phrase.len() {
        return false;
    }
    words.windows(phrase.len()).any(|window| {
        window
            .iter()
            .zip(phrase.iter())
            .all(|(w, p)| w.as_str() == *p)
    })
}

fn is_discourse_filler(word: &str) -> bool {
    matches!(
        word,
        "so" | "but"
            | "and"
            | "well"
            | "ok"
            | "okay"
            | "wait"
            | "hey"
            | "hi"
            | "hmm"
            | "hm"
            | "um"
            | "uh"
            | "actually"
            | "basically"
            | "anyway"
            | "anyways"
            | "also"
            | "then"
            | "like"
            | "right"
            | "yeah"
            | "yes"
            | "no"
            | "alright"
            | "oh"
            | "ah"
            | "btw"
            | "men"
            | "så"
            | "altså"
            | "greit"
            | "nei"
            | "ja"
            | "vent"
            | "hei"
            | "også"
    )
}

fn strip_leading_discourse(words: &[String]) -> &[String] {
    let mut start = 0;
    while start < words.len() && is_discourse_filler(&words[start]) {
        start += 1;
    }
    &words[start..]
}

fn is_status_check_sentence(words: &[String], ends_with_question: bool) -> bool {
    if words.is_empty() || words.len() > 10 {
        return false;
    }
    let core = strip_leading_discourse(words);
    if core.is_empty() {
        return true;
    }
    if ends_with_question
        && core.len() <= 2
        && matches!(
            core[0].as_str(),
            "status"
                | "update"
                | "updates"
                | "working"
                | "live"
                | "fixed"
                | "done"
                | "ready"
                | "finished"
                | "ferdig"
                | "oppdatering"
        )
    {
        return true;
    }
    let joined = core.join(" ");
    let no_apos = joined.replace('\'', "");
    const STATUS_EXACT_OR_PREFIX: &[&str] = &[
        "status",
        "any update",
        "any updates",
        "any news",
        "any progress",
        "did that work",
        "did it work",
        "did that fix",
        "did it pass",
        "did it build",
        "did it finish",
        "did it deploy",
        "did you finish",
        "did it land",
        "did that land",
        "is it done",
        "is it live",
        "is that live",
        "is that done",
        "is it ready",
        "is it fixed",
        "is it working",
        "is it deployed",
        "is it merged",
        "is it running",
        "is it finished",
        "is that working",
        "is that fixed",
        "is that ready",
        "how is it going",
        "hows it going",
        "how did it go",
        "how did that go",
        "hows that going",
        "what is the status",
        "whats the status",
        "what happened",
        "whats happening",
        "whats the update",
        "where are we",
        "are you done",
        "are we done",
        "are you finished",
        "still working",
        "still running",
        "finished yet",
        "done yet",
        "live yet",
        "ready yet",
        "hvordan går det",
        "hvordan gar det",
        "er det ferdig",
        "er den ferdig",
        "er den live",
        "er det live",
        "funket det",
        "virket det",
        "gikk det",
        "noen oppdatering",
        "hva er status",
        "status på",
    ];
    STATUS_EXACT_OR_PREFIX.iter().any(|pat| {
        no_apos == *pat
            || no_apos
                .strip_prefix(pat)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn is_action_verb(word: &str) -> bool {
    matches!(
        word,
        // English engineering, product, workflow, deliverable, and standing-action verbs
        "fix"
            | "repair"
            | "patch"
            | "resolve"
            | "solve"
            | "debug"
            | "diagnose"
            | "troubleshoot"
            | "investigate"
            | "add"
            | "create"
            | "build"
            | "make"
            | "implement"
            | "introduce"
            | "wire"
            | "hook"
            | "integrate"
            | "embed"
            | "mount"
            | "expose"
            | "serve"
            | "update"
            | "upgrade"
            | "downgrade"
            | "change"
            | "modify"
            | "edit"
            | "adjust"
            | "tweak"
            | "tune"
            | "refine"
            | "improve"
            | "enhance"
            | "polish"
            | "optimize"
            | "speed"
            | "accelerate"
            | "raise"
            | "lower"
            | "tighten"
            | "loosen"
            | "strengthen"
            | "harden"
            | "simplify"
            | "streamline"
            | "clean"
            | "cleanup"
            | "tidy"
            | "prune"
            | "trim"
            | "strip"
            | "filter"
            | "gate"
            | "guard"
            | "enforce"
            | "require"
            | "validate"
            | "verify"
            | "audit"
            | "review"
            | "inspect"
            | "check"
            | "refactor"
            | "rewrite"
            | "rework"
            | "redesign"
            | "restructure"
            | "reorganize"
            | "migrate"
            | "port"
            | "convert"
            | "transform"
            | "extract"
            | "split"
            | "merge"
            | "consolidate"
            | "deduplicate"
            | "unify"
            | "align"
            | "sync"
            | "remove"
            | "delete"
            | "drop"
            | "kill"
            | "disable"
            | "enable"
            | "turn"
            | "switch"
            | "toggle"
            | "flip"
            | "swap"
            | "replace"
            | "hide"
            | "show"
            | "display"
            | "render"
            | "highlight"
            | "pin"
            | "unpin"
            | "mute"
            | "unmute"
            | "block"
            | "unblock"
            | "allow"
            | "deny"
            | "reject"
            | "dismiss"
            | "archive"
            | "restore"
            | "revert"
            | "rollback"
            | "undo"
            | "reset"
            | "restart"
            | "reboot"
            | "relaunch"
            | "rebuild"
            | "redeploy"
            | "reinstall"
            | "reconfigure"
            | "configure"
            | "setup"
            | "set"
            | "install"
            | "uninstall"
            | "provision"
            | "bootstrap"
            | "deploy"
            | "ship"
            | "release"
            | "publish"
            | "push"
            | "cut"
            | "bump"
            | "tag"
            | "package"
            | "bundle"
            | "sign"
            | "notarize"
            | "upload"
            | "download"
            | "fetch"
            | "pull"
            | "clone"
            | "fork"
            | "branch"
            | "commit"
            | "design"
            | "architect"
            | "plan"
            | "spec"
            | "draft"
            | "write"
            | "author"
            | "compose"
            | "generate"
            | "produce"
            | "compile"
            | "export"
            | "import"
            | "record"
            | "capture"
            | "log"
            | "track"
            | "monitor"
            | "watch"
            | "alert"
            | "notify"
            | "automate"
            | "schedule"
            | "trigger"
            | "run"
            | "execute"
            | "benchmark"
            | "profile"
            | "measure"
            | "test"
            | "reproduce"
            | "research"
            | "compare"
            | "evaluate"
            | "analyze"
            | "analyse"
            | "survey"
            | "find"
            | "locate"
            | "search"
            | "collect"
            | "gather"
            | "summarize"
            | "document"
            | "book"
            | "reserve"
            | "buy"
            | "purchase"
            | "order"
            | "pay"
            | "submit"
            | "file"
            | "register"
            | "apply"
            | "claim"
            | "cancel"
            | "refund"
            | "send"
            | "email"
            | "message"
            | "call"
            | "ring"
            | "invite"
            | "share"
            | "deliver"
            | "transfer"
            | "move"
            | "copy"
            | "rename"
            | "link"
            | "unlink"
            | "connect"
            | "disconnect"
            | "pair"
            | "unpair"
            | "attach"
            | "detach"
            | "open"
            | "close"
            | "start"
            | "stop"
            | "pause"
            | "work"
            | "focus"
            | "prioritize"
            | "triage"
            | "assign"
            | "delegate"
            | "escalate"
            | "keep"
            | "ensure"
            | "prevent"
            | "avoid"
            | "protect"
            | "secure"
            | "encrypt"
            | "rotate"
            | "revoke"
            | "grant"
            | "approve"
            // Norwegian action verbs (imperative and infinitive)
            | "fiks"
            | "fikse"
            | "reparer"
            | "reparere"
            | "løs"
            | "løse"
            | "feilsøk"
            | "undersøk"
            | "undersøke"
            | "sjekk"
            | "sjekke"
            | "verifiser"
            | "verifisere"
            | "teste"
            | "legg"
            | "legge"
            | "lag"
            | "lage"
            | "opprett"
            | "opprette"
            | "bygg"
            | "bygge"
            | "implementer"
            | "implementere"
            | "innfør"
            | "innføre"
            | "integrer"
            | "oppdater"
            | "oppdatere"
            | "oppgrader"
            | "endre"
            | "juster"
            | "forbedr"
            | "forbedre"
            | "hev"
            | "heve"
            | "stram"
            | "stramme"
            | "forenkle"
            | "rydd"
            | "rydde"
            | "rens"
            | "filtrer"
            | "håndhev"
            | "krev"
            | "refaktorer"
            | "skriv"
            | "skrive"
            | "designe"
            | "planlegg"
            | "migrer"
            | "konverter"
            | "flytt"
            | "flytte"
            | "bytt"
            | "bytte"
            | "erstatt"
            | "erstatte"
            | "splitt"
            | "fjern"
            | "fjerne"
            | "slett"
            | "slette"
            | "deaktiver"
            | "aktiver"
            | "skru"
            | "skjul"
            | "vis"
            | "arkiver"
            | "gjenopprett"
            | "tilbakestill"
            | "stopp"
            | "konfigurer"
            | "sett"
            | "sette"
            | "installer"
            | "avinstaller"
            | "publiser"
            | "sende"
            | "bestill"
            | "bestille"
            | "booke"
            | "kjøp"
            | "kjøpe"
            | "registrer"
            | "lever"
            | "levere"
            | "automatiser"
            | "overvåk"
            | "logg"
            | "fang"
            | "lagre"
            | "eksporter"
            | "importer"
            | "dokumenter"
            | "oppsummer"
            | "sammenlign"
            | "analyser"
            | "finn"
            | "finne"
            | "søk"
            | "hent"
            | "hente"
            | "husk"
            | "huske"
            | "sørg"
            | "sørge"
            | "unngå"
            | "sikre"
            | "beskytt"
            | "koble"
            | "par"
    )
}

fn is_anaphoric_or_filler_object(word: &str) -> bool {
    matches!(
        word,
        "it" | "that"
            | "this"
            | "them"
            | "both"
            | "all"
            | "one"
            | "now"
            | "again"
            | "here"
            | "there"
            | "going"
            | "on"
            | "sense"
            | "det"
            | "den"
            | "dem"
            | "begge"
            | "alle"
            | "nå"
            | "igjen"
    )
}

fn is_bare_pronoun_command(words: &[String]) -> bool {
    words.len() == 2 && is_anaphoric_or_filler_object(&words[1])
}

fn is_noun_subject_followup(word: &str) -> bool {
    matches!(
        word,
        "is" | "was"
            | "were"
            | "are"
            | "has"
            | "had"
            | "looks"
            | "seems"
            | "sounds"
            | "feels"
            | "worked"
            | "works"
            | "passed"
            | "succeeded"
            | "finished"
            | "completed"
            | "only"
            | "already"
            | "never"
            | "always"
            | "usually"
            | "sometimes"
            | "er"
            | "var"
            | "har"
            | "ser"
            | "virker"
            | "funker"
    )
}

fn clause_has_imperative_action(words: &[String]) -> bool {
    let mut slice = strip_leading_discourse(words);
    loop {
        if slice.is_empty() {
            return false;
        }
        if matches!(
            slice[0].as_str(),
            "please" | "pls" | "plz" | "just" | "first" | "next" | "finally" | "bare" | "først"
        ) {
            slice = &slice[1..];
            continue;
        }
        if words_starts_with(slice, &["go", "ahead", "and"]) {
            slice = &slice[3..];
            continue;
        }
        if words_starts_with(slice, &["let's"]) || words_starts_with(slice, &["lets"]) {
            slice = &slice[1..];
            continue;
        }
        if words_starts_with(slice, &["let", "us"]) || words_starts_with(slice, &["la", "oss"]) {
            slice = &slice[2..];
            continue;
        }
        break;
    }
    if slice.len() < 2 {
        return false;
    }
    let verb = slice[0].as_str();
    if !is_action_verb(verb) {
        return false;
    }
    if is_bare_pronoun_command(slice) || is_noun_subject_followup(&slice[1]) {
        return false;
    }
    // `open` is frequently an adjective ("open code", "open source"): require a determiner.
    if verb == "open"
        && !matches!(
            slice[1].as_str(),
            "a" | "an" | "the" | "my" | "our" | "this" | "that" | "new"
        )
    {
        return false;
    }
    if verb == "work" {
        return slice.len() >= 3 && slice[1] == "on";
    }
    if verb == "set" {
        return slice.len() >= 3 || slice[1] == "up";
    }
    if matches!(verb, "stop" | "make" | "check") {
        return slice.len() >= 3 && !(verb == "make" && slice[1] == "sense");
    }
    if verb == "keep" {
        return slice.len() >= 4;
    }
    true
}

fn is_polite_action_request(core: &[String]) -> Option<bool> {
    let prefix_len = if words_starts_with(core, &["can", "you"])
        || words_starts_with(core, &["can", "u"])
        || words_starts_with(core, &["could", "you"])
        || words_starts_with(core, &["could", "u"])
        || words_starts_with(core, &["would", "you"])
        || words_starts_with(core, &["would", "u"])
        || words_starts_with(core, &["will", "you"])
        || words_starts_with(core, &["will", "u"])
        || words_starts_with(core, &["can", "we"])
        || words_starts_with(core, &["could", "we"])
        || words_starts_with(core, &["kan", "du"])
        || words_starts_with(core, &["kunne", "du"])
        || words_starts_with(core, &["vil", "du"])
        || words_starts_with(core, &["gidder", "du"])
        || words_starts_with(core, &["kan", "vi"])
        || words_starts_with(core, &["kunne", "vi"])
    {
        2
    } else {
        return None;
    };

    let mut idx = prefix_len;
    let mut skipped = 0;
    while idx < core.len()
        && skipped < 4
        && matches!(
            core[idx].as_str(),
            "please"
                | "pls"
                | "plz"
                | "just"
                | "also"
                | "quickly"
                | "maybe"
                | "help"
                | "me"
                | "us"
                | "go"
                | "ahead"
                | "and"
                | "try"
                | "to"
                | "bare"
                | "også"
                | "gjerne"
                | "prøve"
                | "å"
        )
    {
        idx += 1;
        skipped += 1;
    }

    let after = &core[idx..];
    if after.len() >= 2 && is_action_verb(&after[0]) && !is_bare_pronoun_command(after) {
        if after[0] == "open"
            && !matches!(
                after[1].as_str(),
                "a" | "an" | "the" | "my" | "our" | "this" | "that" | "new"
            )
        {
            return Some(false);
        }
        return Some(true);
    }
    // "Can we get a ..." / "Kan vi få en ..." feature/deliverable requests
    if after.len() >= 3
        && matches!(after[0].as_str(), "get" | "have" | "få")
        && matches!(after[1].as_str(), "a" | "an" | "the" | "en" | "et")
    {
        return Some(true);
    }
    // Compound request where a second clause asks for a tangible deliverable ("... and produce a PDF report").
    for pos in idx..core.len() {
        if matches!(core[pos].as_str(), "and" | "og")
            && let Some(verb) = core.get(pos + 1)
            && matches!(
                verb.as_str(),
                "produce"
                    | "write"
                    | "create"
                    | "build"
                    | "fix"
                    | "add"
                    | "generate"
                    | "draft"
                    | "export"
                    | "send"
                    | "ship"
                    | "deploy"
                    | "lag"
                    | "skriv"
                    | "fiks"
                    | "bygg"
            )
            && core.len() >= pos + 3
        {
            return Some(true);
        }
    }
    Some(false)
}

fn is_feature_proposal_question(core: &[String]) -> bool {
    if words_starts_with(core, &["what", "if", "we"])
        && core.get(3).is_some_and(|w| {
            is_action_verb(w) || matches!(w.as_str(), "had" | "have" | "support" | "use")
        })
    {
        return true;
    }
    if words_starts_with(core, &["how", "about"])
        && core.get(2).is_some_and(|w| {
            matches!(
                w.as_str(),
                "adding"
                    | "building"
                    | "making"
                    | "creating"
                    | "having"
                    | "supporting"
                    | "showing"
                    | "moving"
                    | "a"
                    | "an"
            )
        })
    {
        return true;
    }
    words_starts_with(core, &["hva", "om", "vi"])
        && core.get(3).is_some_and(|w| {
            matches!(
                w.as_str(),
                "legger" | "lager" | "bygger" | "endrer" | "støtter" | "har"
            )
        })
}

fn starts_with_informational_opener(core: &[String]) -> bool {
    const INFO_PREFIXES: &[&[&str]] = &[
        &["what", "is"],
        &["what's"],
        &["whats"],
        &["what", "are"],
        &["what", "does"],
        &["what", "do"],
        &["what", "did"],
        &["what", "was"],
        &["what", "were"],
        &["what", "would"],
        &["how", "does"],
        &["how", "do"],
        &["how", "did"],
        &["how", "is"],
        &["how", "are"],
        &["how", "would"],
        &["why", "does"],
        &["why", "do"],
        &["why", "did"],
        &["why", "is"],
        &["why", "are"],
        &["why", "would"],
        &["are", "you", "saying"],
        &["do", "you", "mean"],
        &["so", "you", "mean"],
        &["tell", "me", "about"],
        &["tell", "me", "how"],
        &["tell", "me", "why"],
        &["tell", "me", "what"],
        &["explain"],
        &["help", "me", "understand"],
        &["hva", "er"],
        &["hva", "betyr"],
        &["hva", "mener"],
        &["hvordan", "fungerer"],
        &["hvordan", "virker"],
        &["hvorfor"],
        &["fortell", "meg"],
        &["forklar"],
        &["mener", "du"],
    ];
    INFO_PREFIXES
        .iter()
        .any(|prefix| words_starts_with(core, prefix))
}

fn is_conditional_prefix_before(words: &[String], start: usize) -> bool {
    if start == 0 {
        return false;
    }
    if matches!(
        words[start - 1].as_str(),
        "if" | "hvis"
            | "when"
            | "whenever"
            | "når"
            | "whether"
            | "unless"
            | "until"
            | "because"
            | "since"
            | "why"
    ) {
        return true;
    }
    start >= 2 && matches!(words[start - 2].as_str(), "if" | "hvis")
}

fn words_contains_non_conditional_phrase(words: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || words.len() < phrase.len() {
        return false;
    }
    words
        .windows(phrase.len())
        .enumerate()
        .any(|(idx, window)| {
            window
                .iter()
                .zip(phrase.iter())
                .all(|(w, p)| w.as_str() == *p)
                && !is_conditional_prefix_before(words, idx)
        })
}

fn is_explanatory_prose_sentence(words: &[String]) -> bool {
    if words.is_empty() {
        return false;
    }
    if matches!(
        words[0].as_str(),
        "well" | "because" | "since" | "aha" | "hmm" | "hm" | "right"
    ) {
        return true;
    }
    if words_starts_with(words, &["so", "you"])
        || words_starts_with(words, &["so", "it"])
        || words_starts_with(words, &["so", "basically"])
        || words_starts_with(words, &["then", "you"])
    {
        return true;
    }
    words_contains_phrase(words, &["thats", "why"])
        || words_contains_phrase(words, &["that's", "why"])
        || words_contains_phrase(words, &["that", "is", "why"])
        || words_contains_phrase(words, &["practical", "consequence"])
}

fn is_modal_action_verb(word: &str) -> bool {
    is_action_verb(word)
        || matches!(
            word,
            "support"
                | "handle"
                | "have"
                | "get"
                | "allow"
                | "let"
                | "give"
                | "stop"
                | "keep"
                | "ensure"
                | "prevent"
                | "avoid"
        )
}

fn words_contains_action_modal_to(words: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || words.len() <= phrase.len() {
        return false;
    }
    words
        .windows(phrase.len())
        .enumerate()
        .any(|(idx, window)| {
            if !window
                .iter()
                .zip(phrase.iter())
                .all(|(w, p)| w.as_str() == *p)
                || is_conditional_prefix_before(words, idx)
            {
                return false;
            }
            let mut next = idx + phrase.len();
            if words.get(next).is_some_and(|w| {
                matches!(
                    w.as_str(),
                    "not" | "also" | "first" | "quickly" | "really" | "actually" | "just"
                )
            }) {
                next += 1;
            }
            words.get(next).is_some_and(|w| is_modal_action_verb(w))
        })
}

fn has_modal_or_desire_directive(words: &[String], core: &[String]) -> bool {
    let is_hypothetical = matches!(
        core.first().map(String::as_str),
        Some("if" | "hvis" | "when" | "whenever" | "når")
    );
    if is_hypothetical {
        return false;
    }

    const EXPLICIT_DIRECTIVES: &[&[&str]] = &[
        &["i", "need", "you", "to"],
        &["i", "want", "you", "to"],
        &["want", "you", "to"],
        &["need", "you", "to"],
        &["i'd", "like", "you", "to"],
        &["id", "like", "you", "to"],
        &["i", "would", "like", "you", "to"],
        &["i'd", "like", "us", "to"],
        &["id", "like", "us", "to"],
        &["i", "would", "like", "us", "to"],
        &["i", "want", "it", "to"],
        &["i", "want", "us", "to"],
        &["i", "want", "a"],
        &["i", "want", "an"],
        &["i", "want", "the"],
        &["we", "want", "a"],
        &["we", "want", "the"],
        &["i'd", "like", "a"],
        &["id", "like", "a"],
        &["i", "would", "like", "a"],
        &["we", "need", "a"],
        &["i", "need", "a"],
        &["we", "need", "an"],
        &["i", "need", "an"],
        &["make", "sure"],
        &["be", "sure", "to"],
        &["don't", "forget", "to"],
        &["dont", "forget", "to"],
        &["remember", "to"],
        &["jeg", "vil", "ha"],
        &["jeg", "vil", "at"],
        &["jeg", "vil", "gjerne"],
        &["vi", "vil", "ha"],
        &["vi", "vil", "at"],
        &["vil", "at", "du"],
        &["sørg", "for"],
        &["husk", "å"],
        &["pass", "på", "at"],
    ];
    if EXPLICIT_DIRECTIVES
        .iter()
        .any(|phrase| words_contains_non_conditional_phrase(words, phrase))
    {
        return true;
    }

    if is_explanatory_prose_sentence(words) {
        return false;
    }

    const DESIRE_TO_DIRECTIVES: &[&[&str]] = &[
        &["i", "want", "to"],
        &["we", "want", "to"],
        &["i'd", "like", "to"],
        &["id", "like", "to"],
        &["i", "would", "like", "to"],
    ];
    if DESIRE_TO_DIRECTIVES
        .iter()
        .any(|phrase| words_contains_non_conditional_phrase(words, phrase))
    {
        return true;
    }

    const ACTION_TO_MODALS: &[&[&str]] = &[
        &["we", "need", "to"],
        &["i", "need", "to"],
        &["you", "need", "to"],
        &["we", "have", "to"],
        &["i", "have", "to"],
        &["you", "have", "to"],
        &["need", "to"],
        &["needs", "to"],
    ];
    if ACTION_TO_MODALS
        .iter()
        .any(|phrase| words_contains_action_modal_to(words, phrase))
    {
        return true;
    }

    const GENERAL_DIRECTIVES: &[&[&str]] = &[
        &["we", "should"],
        &["you", "should"],
        &["we", "must"],
        &["you", "must"],
        &["vi", "må"],
        &["jeg", "må"],
        &["du", "må"],
        &["vi", "trenger"],
        &["jeg", "trenger"],
        &["vi", "bør"],
        &["vi", "burde"],
        &["du", "bør"],
        &["need", "a"],
        &["need", "an"],
        &["it", "should"],
        &["this", "should"],
        &["that", "should"],
        &["should", "be", "able", "to"],
        &["should", "have"],
        &["should", "support"],
        &["should", "show"],
        &["should", "allow"],
        &["should", "reject"],
        &["should", "skip"],
        &["should", "strip"],
        &["should", "not"],
        &["shouldn't"],
        &["shouldnt"],
        &["should", "never"],
        &["should", "always"],
        &["must", "be"],
        &["must", "have"],
        &["must", "not"],
        &["must", "never"],
        &["must", "always"],
        &["må", "fikse"],
        &["må", "legge"],
        &["må", "bygge"],
        &["må", "lage"],
        &["må", "oppdatere"],
        &["må", "forbedre"],
        &["må", "endre"],
        &["må", "fjerne"],
        &["må", "støtte"],
        &["må", "ha"],
        &["må", "kunne"],
        &["må", "ikke"],
        &["må", "alltid"],
        &["må", "aldri"],
        &["trenger", "å"],
        &["trenger", "en"],
        &["trenger", "et"],
        &["det", "bør"],
        &["den", "bør"],
        &["burde", "ha"],
        &["bør", "ha"],
        &["bør", "støtte"],
        &["bør", "ikke"],
    ];
    GENERAL_DIRECTIVES
        .iter()
        .any(|phrase| words_contains_non_conditional_phrase(words, phrase))
}

fn has_feature_proposal_phrase(words: &[String]) -> bool {
    const PROPOSALS: &[&[&str]] = &[
        &["would", "be", "interesting", "to"],
        &["would", "be", "nice", "to"],
        &["would", "be", "great", "to"],
        &["would", "be", "cool", "to"],
        &["would", "be", "useful", "to"],
        &["would", "be", "awesome", "to"],
        &["would", "be", "helpful", "to"],
        &["would", "be", "better", "to"],
        &["would", "be", "interesting", "if"],
        &["would", "be", "nice", "if"],
        &["would", "be", "great", "if"],
        &["would", "be", "cool", "if"],
        &["would", "be", "useful", "if"],
        &["would", "be", "awesome", "if"],
        &["would", "be", "helpful", "if"],
        &["would", "be", "better", "if"],
        &["would", "love", "to", "have"],
        &["would", "love", "if"],
        &["would", "love", "a"],
        &["would", "love", "an"],
        &["hadde", "vært", "kult", "å"],
        &["hadde", "vært", "fint", "å"],
        &["hadde", "vært", "bra", "å"],
        &["hadde", "vært", "interessant", "å"],
        &["hadde", "vært", "nyttig", "å"],
        &["hadde", "vært", "kult", "med"],
        &["hadde", "vært", "fint", "med"],
        &["hadde", "vært", "bra", "med"],
    ];
    PROPOSALS
        .iter()
        .any(|phrase| words_contains_phrase(words, phrase))
}

fn has_standing_rule_signal(words: &[String], core: &[String]) -> bool {
    if core.len() >= 3
        && matches!(core[0].as_str(), "always" | "never" | "alltid" | "aldri")
        && is_action_verb(&core[1])
    {
        return true;
    }
    if core.len() >= 4
        && matches!(core[0].as_str(), "don't" | "dont" | "ikke")
        && is_action_verb(&core[1])
    {
        return true;
    }
    if core.len() >= 5 && words_starts_with(core, &["do", "not"]) && is_action_verb(&core[2]) {
        return true;
    }
    if core.len() >= 4 && core[0] == "stop" && core[1].ends_with("ing") {
        return true;
    }
    if core.len() >= 4 && words_starts_with(core, &["slutt", "å"]) {
        return true;
    }
    if words.len() >= 4 {
        const RULE_PHRASES: &[&[&str]] = &[
            &["from", "now", "on"],
            &["going", "forward"],
            &["standing", "rule"],
            &["new", "rule"],
            &["fra", "nå", "av"],
        ];
        if RULE_PHRASES
            .iter()
            .any(|phrase| words_contains_phrase(words, phrase))
        {
            return true;
        }
    }
    false
}

fn has_bug_report_signal(words: &[String], core: &[String]) -> bool {
    if matches!(core.first().map(String::as_str), Some("if" | "hvis")) {
        return false;
    }
    if words_contains_phrase(words, &["i", "don't", "think"])
        || words_contains_phrase(words, &["i", "dont", "think"])
    {
        return false;
    }
    const BUG_PHRASES: &[&[&str]] = &[
        &["crashes"],
        &["crashed"],
        &["crashing"],
        &["is", "broken"],
        &["are", "broken"],
        &["does", "nothing"],
        &["did", "nothing"],
        &["doesn't", "work"],
        &["doesnt", "work"],
        &["don't", "work"],
        &["dont", "work"],
        &["not", "working"],
        &["stopped", "working"],
        &["isn't", "working"],
        &["isnt", "working"],
        &["keeps", "crashing"],
        &["keeps", "failing"],
        &["keeps", "disconnecting"],
        &["keeps", "freezing"],
        &["freezes"],
        &["froze"],
        &["is", "frozen"],
        &["hangs"],
        &["is", "stuck"],
        &["stuck", "on"],
        &["blank", "screen"],
        &["white", "screen"],
        &["black", "screen"],
        &["fails", "to"],
        &["failing", "to"],
        &["throws", "an", "error"],
        &["401", "unauthorized"],
        &["500", "error"],
        &["502", "error"],
        &["503", "error"],
        &["krasjer"],
        &["kræsjer"],
        &["krasjet"],
        &["virker", "ikke"],
        &["funker", "ikke"],
        &["fungerer", "ikke"],
        &["gjør", "ingenting"],
        &["henger", "seg"],
        &["fryser"],
        &["er", "ødelagt"],
        &["sluttet", "å", "virke"],
        &["åpner", "ikke"],
        &["laster", "ikke"],
        &["kobler", "ikke", "til"],
        &["lukker", "ikke"],
    ];
    if BUG_PHRASES
        .iter()
        .any(|phrase| words_contains_phrase(words, phrase))
    {
        return true;
    }
    // Concrete app/system failure: "won't open", "can't close", "won't load", etc.
    for pair in words.windows(2) {
        if matches!(
            pair[0].as_str(),
            "won't" | "wont" | "can't" | "cant" | "cannot"
        ) && matches!(
            pair[1].as_str(),
            "open"
                | "close"
                | "load"
                | "start"
                | "stop"
                | "connect"
                | "save"
                | "send"
                | "play"
                | "sync"
                | "update"
                | "install"
                | "build"
                | "compile"
                | "run"
                | "render"
                | "scroll"
                | "refresh"
                | "dismiss"
                | "pair"
                | "login"
                | "sign"
                | "boot"
                | "respond"
                | "work"
                | "switch"
                | "navigate"
                | "tap"
                | "click"
        ) {
            return true;
        }
    }
    false
}

fn sentence_has_actionable_intent(sentence: &str, ends_with_question: bool) -> bool {
    let words = tokenize_words(sentence);
    if words.is_empty() || is_status_check_sentence(&words, ends_with_question) {
        return false;
    }
    let core = strip_leading_discourse(&words);
    if core.is_empty() {
        return false;
    }
    if let Some(is_action) = is_polite_action_request(core) {
        return is_action;
    }
    if is_feature_proposal_question(core) {
        return true;
    }
    if ends_with_question || starts_with_informational_opener(core) {
        return false;
    }
    if clause_has_imperative_action(&words)
        || has_modal_or_desire_directive(&words, core)
        || has_feature_proposal_phrase(&words)
        || has_standing_rule_signal(&words, core)
        || has_bug_report_signal(&words, core)
    {
        return true;
    }
    // Check comma-separated subclauses for imperative or standing-rule directives
    // (e.g. "First check the logs, then fix the timeout").
    if sentence.contains(',') {
        for sub in sentence.split(',') {
            let sub_words = tokenize_words(sub);
            if sub_words.is_empty() {
                continue;
            }
            let sub_core = strip_leading_discourse(&sub_words);
            if clause_has_imperative_action(&sub_words)
                || has_standing_rule_signal(&sub_words, sub_core)
            {
                return true;
            }
        }
    }
    false
}

fn has_explicit_agent_directive(words: &[String], cleaned: &str) -> bool {
    const DIRECT_PHRASES: &[&[&str]] = &[
        &["want", "you", "to"],
        &["need", "you", "to"],
        &["like", "you", "to"],
        &["can", "you"],
        &["can", "u"],
        &["could", "you"],
        &["could", "u"],
        &["would", "you"],
        &["will", "you"],
        &["kan", "du"],
        &["kunne", "du"],
        &["vil", "at", "du"],
        &["please"],
        &["pls"],
        &["plz"],
        &["make", "sure"],
        &["don't", "forget"],
        &["dont", "forget"],
        &["remember", "to"],
        &["remember", "till"],
        &["remember", "for", "later"],
        &["sørg", "for"],
        &["husk", "å"],
    ];
    if DIRECT_PHRASES
        .iter()
        .any(|phrase| words_contains_phrase(words, phrase))
    {
        return true;
    }
    if has_feature_proposal_phrase(words) {
        return true;
    }
    for (sentence, _) in split_sentences(cleaned) {
        let s_words = tokenize_words(&sentence);
        if s_words.is_empty() {
            continue;
        }
        let s_core = strip_leading_discourse(&s_words);
        if s_core.is_empty() {
            continue;
        }
        if is_polite_action_request(s_core) == Some(true)
            || has_standing_rule_signal(&s_words, s_core)
            || clause_has_imperative_action(&s_words)
        {
            return true;
        }
        if s_core.len() >= 3 && s_core[0] == "ask" {
            return true;
        }
    }
    false
}

fn is_reply_to_agent_question(cleaned: &str, last_agent_message_was_question: bool) -> bool {
    if !last_agent_message_was_question {
        return false;
    }
    let words = tokenize_words(cleaned);
    if words.is_empty() {
        return false;
    }
    if words.len() > 8 {
        let starts_like_conversational_answer = matches!(
            words[0].as_str(),
            "well"
                | "right"
                | "aha"
                | "hmm"
                | "hm"
                | "so"
                | "because"
                | "basically"
                | "actually"
                | "yes"
                | "yeah"
                | "yep"
                | "yup"
                | "no"
                | "nope"
                | "nah"
                | "ja"
                | "nei"
                | "fordi"
                | "altså"
                | "vel"
        ) || words_starts_with(&words, &["i", "think"])
            || words_starts_with(&words, &["i", "guess"])
            || words_starts_with(&words, &["i", "believe"])
            || words_starts_with(&words, &["i", "suppose"])
            || words_starts_with(&words, &["from", "what"])
            || words_starts_with(&words, &["the", "reason"])
            || words_starts_with(&words, &["jeg", "tror"])
            || words_starts_with(&words, &["jeg", "tenker"]);
        return starts_like_conversational_answer && !has_explicit_agent_directive(&words, cleaned);
    }
    let starts_like_answer = matches!(
        words[0].as_str(),
        "yes"
            | "yeah"
            | "yep"
            | "yup"
            | "sure"
            | "ok"
            | "okay"
            | "no"
            | "nope"
            | "nah"
            | "ja"
            | "nei"
            | "use"
            | "keep"
            | "pick"
            | "choose"
            | "go"
            | "do"
            | "try"
            | "just"
            | "only"
            | "either"
            | "both"
            | "neither"
            | "none"
            | "all"
            | "first"
            | "second"
            | "third"
            | "last"
            | "option"
            | "choice"
            | "alternativ"
            | "the"
            | "that"
            | "this"
            | "it"
            | "probably"
            | "maybe"
            | "actually"
            | "well"
            | "bruk"
            | "velg"
            | "ta"
            | "behold"
            | "den"
            | "det"
            | "kanskje"
    ) || words_starts_with(&words, &["i", "think"]);
    if starts_like_answer {
        return true;
    }
    // Allow a genuine fresh standalone directive (>= 4 words starting with a strong verb/directive)
    // even if the agent's previous reply ended with a question like "Anything else?".
    if words.len() < 4 {
        return true;
    }
    let has_strong_fresh_directive = matches!(
        words[0].as_str(),
        "fix"
            | "add"
            | "build"
            | "create"
            | "make"
            | "implement"
            | "refactor"
            | "remove"
            | "delete"
            | "update"
            | "deploy"
            | "ship"
            | "design"
            | "research"
            | "produce"
            | "raise"
            | "improve"
            | "investigate"
            | "book"
            | "submit"
            | "always"
            | "never"
            | "fiks"
            | "bygg"
            | "lag"
            | "opprett"
            | "fjern"
            | "slett"
            | "oppdater"
            | "forbedre"
    ) || words_starts_with(&words, &["we", "need", "to"])
        || words_starts_with(&words, &["i", "want", "you", "to"])
        || words_starts_with(&words, &["vi", "må"]);
    !has_strong_fresh_directive
}

/// Precision-first qualification gate for Host prompt-ingress intention capture.
///
/// Requires positive actionable intent (imperative/polite directive, modal commitment,
/// feature/design proposal, standing rule, or concrete bug report) and rejects pure Q&A,
/// conceptual discussion, status checks, and short answers to an agent's question.
pub fn qualifies_as_intention(text: &str, last_agent_message_was_question: bool) -> bool {
    let cleaned = strip_attachment_paths(text);
    if is_trivial_prompt(&cleaned) {
        return false;
    }
    if is_reply_to_agent_question(&cleaned, last_agent_message_was_question) {
        return false;
    }
    split_sentences(&cleaned)
        .into_iter()
        .any(|(sentence, is_question)| sentence_has_actionable_intent(&sentence, is_question))
}

fn derive_title_from_prompt(text: &str) -> String {
    let stripped = strip_attachment_paths(text);
    let effective = if stripped.trim().is_empty() {
        text.trim()
    } else {
        stripped.trim()
    };
    let first_line = effective
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(effective);
    let cleaned = first_line
        .trim_start_matches(|c: char| matches!(c, '#' | '-' | '*' | '>' | ' '))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let source = if cleaned.is_empty() {
        effective
    } else {
        cleaned.as_str()
    };
    const MAX_CHARS: usize = 84;
    if source.chars().count() <= MAX_CHARS {
        return source.to_string();
    }
    let prefix: String = source.chars().take(MAX_CHARS).collect();
    if let Some(cut) = prefix.rfind(char::is_whitespace)
        && cut >= 24
    {
        format!("{}…", prefix[..cut].trim_end())
    } else {
        format!("{}…", prefix.trim_end())
    }
}

fn slugify_session_hint(owner: &str) -> String {
    let head = owner.split('(').next().unwrap_or(owner).trim();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in head.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn clean_evidence(items: Vec<IntentionEvidence>) -> Vec<IntentionEvidence> {
    items
        .into_iter()
        .filter_map(|ev| {
            let kind = ev.kind.trim();
            let label = ev.label.trim();
            let target = ev.target.trim();
            if label.is_empty() && target.is_empty() {
                return None;
            }
            Some(IntentionEvidence {
                kind: if kind.is_empty() {
                    default_evidence_kind()
                } else {
                    kind.to_string()
                },
                label: label.to_string(),
                target: target.to_string(),
            })
        })
        .collect()
}

fn merge_evidence(
    existing: &[IntentionEvidence],
    incoming: Vec<IntentionEvidence>,
) -> Vec<IntentionEvidence> {
    let mut out = existing.to_vec();
    for ev in clean_evidence(incoming) {
        let dup = out.iter().any(|cur| {
            cur.kind.eq_ignore_ascii_case(&ev.kind)
                && cur.label == ev.label
                && cur.target == ev.target
        });
        if !dup {
            out.push(ev);
        }
    }
    out
}

fn append_prompt_entries(
    existing_entries: &mut Vec<PromptEntry>,
    existing_prompts: &mut Vec<String>,
    incoming: Vec<PromptEntry>,
    default_session: &str,
    now_ms: i64,
) {
    for mut entry in incoming {
        let trimmed = entry.text.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        entry.text = trimmed;
        if entry.id.trim().is_empty() {
            entry.id = format!("pe-{}", ids::hex(6));
        } else {
            entry.id = entry.id.trim().to_string();
        }
        if entry.session.trim().is_empty() {
            entry.session = default_session.to_string();
        }
        if entry.timestamp_ms <= 0 {
            entry.timestamp_ms = now_ms;
        }
        let dup_id = existing_entries.iter().any(|e| e.id == entry.id);
        let dup_msg = !entry.message_id.is_empty()
            && existing_entries
                .iter()
                .any(|e| !e.message_id.is_empty() && e.message_id == entry.message_id);
        if dup_id || dup_msg {
            continue;
        }
        if !existing_prompts.iter().any(|p| p == &entry.text) {
            existing_prompts.push(entry.text.clone());
        }
        existing_entries.push(entry);
    }
}

fn append_source_prompts(
    existing_entries: &mut Vec<PromptEntry>,
    existing_prompts: &mut Vec<String>,
    incoming: Vec<String>,
    default_session: &str,
    now_ms: i64,
) {
    for raw in incoming {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !existing_prompts.iter().any(|p| p == trimmed) {
            existing_prompts.push(trimmed.to_string());
        }
        if !existing_entries.iter().any(|e| e.text == trimmed) {
            existing_entries.push(PromptEntry {
                id: format!("pe-{}", ids::hex(6)),
                text: trimmed.to_string(),
                session: default_session.to_string(),
                timestamp_ms: now_ms,
                message_id: String::new(),
            });
        }
    }
}

fn evidence_required_error() -> ApiError {
    ApiError::custom(
        StatusCode::BAD_REQUEST,
        EVIDENCE_REQUIRED_MSG,
        json!({
            "error": "evidence_required",
            "message": EVIDENCE_REQUIRED_MSG,
        }),
    )
}

fn normalize_loaded_record(mut rec: TrackedIntentionRecord, now_ms: i64) -> TrackedIntentionRecord {
    rec.id = rec.id.trim().to_string();
    rec.status = normalize_status(&rec.status).to_string();
    if rec.created_at <= 0 {
        rec.created_at = if rec.updated_at > 0 {
            rec.updated_at
        } else {
            now_ms
        };
    }
    if rec.updated_at <= 0 {
        rec.updated_at = rec.created_at;
    }
    if rec.prompt_entries.is_empty() && !rec.source_prompts.is_empty() {
        for (idx, text) in rec.source_prompts.iter().enumerate() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                rec.prompt_entries.push(PromptEntry {
                    id: format!("pe-legacy-{}-{idx}", rec.id),
                    text: trimmed.to_string(),
                    session: rec.owner_session.clone(),
                    timestamp_ms: rec.created_at,
                    message_id: String::new(),
                });
            }
        }
    }
    if rec.source_prompts.is_empty() && !rec.prompt_entries.is_empty() {
        for entry in &rec.prompt_entries {
            let trimmed = entry.text.trim();
            if !trimmed.is_empty() && !rec.source_prompts.iter().any(|p| p == trimmed) {
                rec.source_prompts.push(trimmed.to_string());
            }
        }
    }
    if rec.status_history.is_empty() {
        rec.status_history.push(StatusHistoryEntry {
            status: rec.status.clone(),
            at_ms: rec.created_at,
            actor: "migrated".to_string(),
            note: String::new(),
        });
    }
    rec.evidence = clean_evidence(rec.evidence);
    rec
}

fn extract_evidence_from_text(text: &str, prompts: &[String]) -> Vec<IntentionEvidence> {
    let mut out: Vec<IntentionEvidence> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for prompt in prompts {
        let trimmed = prompt.trim();
        if !trimmed.is_empty() && seen.insert(("prompt".to_string(), trimmed.to_string())) {
            out.push(IntentionEvidence {
                kind: "prompt".to_string(),
                label: trimmed.to_string(),
                target: trimmed.to_string(),
            });
        }
    }

    for token in text.split_whitespace() {
        let clean = token.trim_matches(|c: char| {
            matches!(
                c,
                ',' | '.' | ';' | ':' | '(' | ')' | '[' | ']' | '"' | '\''
            )
        });
        if clean.starts_with("https://") || clean.starts_with("http://") {
            if seen.insert(("url".to_string(), clean.to_string())) {
                out.push(IntentionEvidence {
                    kind: "url".to_string(),
                    label: clean.to_string(),
                    target: clean.to_string(),
                });
            }
        } else if let Some(rest) = clean.strip_prefix('#') {
            if !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_digit())
                && seen.insert(("pr".to_string(), clean.to_string()))
            {
                out.push(IntentionEvidence {
                    kind: "pr".to_string(),
                    label: format!("PR {clean}"),
                    target: clean.to_string(),
                });
            }
        } else if clean.contains('#') && clean.contains('/') {
            let parts: Vec<&str> = clean.split('#').collect();
            if parts.len() == 2
                && !parts[1].is_empty()
                && parts[1].chars().all(|c| c.is_ascii_digit())
                && seen.insert(("pr".to_string(), clean.to_string()))
            {
                out.push(IntentionEvidence {
                    kind: "pr".to_string(),
                    label: clean.to_string(),
                    target: format!("https://github.com/{}/pull/{}", parts[0], parts[1]),
                });
            }
        } else if clean.starts_with("wt-")
            || clean.starts_with("feat/")
            || clean.starts_with("fix/")
        {
            if seen.insert(("branch".to_string(), clean.to_string())) {
                out.push(IntentionEvidence {
                    kind: "branch".to_string(),
                    label: clean.to_string(),
                    target: clean.to_string(),
                });
            }
        }
    }

    if !text.trim().is_empty() {
        out.push(IntentionEvidence {
            kind: "note".to_string(),
            label: "Audit / checkpoint".to_string(),
            target: text.trim().to_string(),
        });
    }

    out
}

fn record_from_register_seed(seed: RegisterSeedItem, now_ms: i64) -> TrackedIntentionRecord {
    let status = normalize_status(&seed.status).to_string();
    let owner_name = seed
        .owner
        .split('(')
        .next()
        .unwrap_or(&seed.owner)
        .trim()
        .to_string();
    let owner_session = slugify_session_hint(&seed.owner);
    let evidence = extract_evidence_from_text(&seed.evidence_or_next_action, &seed.prompts);
    let id = seed.id.trim().to_string();
    let prompt_entries: Vec<PromptEntry> = seed
        .prompts
        .iter()
        .enumerate()
        .filter_map(|(idx, text)| {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| PromptEntry {
                id: format!("pe-import-{id}-{idx}"),
                text: trimmed.to_string(),
                session: owner_session.clone(),
                timestamp_ms: now_ms,
                message_id: String::new(),
            })
        })
        .collect();
    TrackedIntentionRecord {
        id,
        title: seed.title.trim().to_string(),
        summary: seed.evidence_or_next_action.trim().to_string(),
        status: status.clone(),
        source_prompts: seed.prompts,
        prompt_entries,
        status_history: vec![StatusHistoryEntry {
            status,
            at_ms: now_ms,
            actor: "import".to_string(),
            note: "Imported via register payload".to_string(),
        }],
        owner_session,
        owner_name,
        worker_sessions: Vec::new(),
        progress: None,
        completed_steps: 0,
        total_steps: 0,
        checkpoint: seed.evidence_or_next_action.trim().to_string(),
        evidence,
        linked_plan_id: String::new(),
        superseded_by: None,
        created_at: now_ms,
        updated_at: now_ms,
    }
}

fn parse_import_payload(bytes: &[u8], now_ms: i64) -> Result<Vec<TrackedIntentionRecord>, String> {
    let val: Value = serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    let arr = if let Some(items) = val.as_array() {
        items.clone()
    } else if let Some(items) = val.get("items").and_then(Value::as_array) {
        items.clone()
    } else if let Some(items) = val.get("intentions").and_then(Value::as_array) {
        items.clone()
    } else {
        return Err("expected a JSON array or object with 'items'/'intentions' array".to_string());
    };

    let mut parsed = Vec::with_capacity(arr.len());
    for entry in arr {
        let is_register_seed = entry.get("evidence_or_next_action").is_some()
            || (entry.get("prompts").is_some() && entry.get("source_prompts").is_none());
        if is_register_seed {
            let seed: RegisterSeedItem =
                serde_json::from_value(entry).map_err(|e| format!("invalid register item: {e}"))?;
            if valid_id(seed.id.trim()) {
                parsed.push(record_from_register_seed(seed, now_ms));
            }
        } else {
            let rec: TrackedIntentionRecord = serde_json::from_value(entry)
                .map_err(|e| format!("invalid intention item: {e}"))?;
            let rec = normalize_loaded_record(rec, now_ms);
            if !valid_id(&rec.id) {
                continue;
            }
            parsed.push(rec);
        }
    }
    Ok(parsed)
}

/// Loads saved tracked intentions from `<root>/items.json` ONLY.
/// Never auto-seeds phantom records from `issue_register.json` on a fresh Host.
fn load_tracked_records(root: &Path, now_ms: i64) -> Vec<TrackedIntentionRecord> {
    let items_path = root.join(ITEMS_FILE);
    if let Ok(bytes) = std::fs::read(&items_path)
        && let Ok(records) = parse_import_payload(&bytes, now_ms)
    {
        return records;
    }
    Vec::new()
}

fn save_tracked_records(root: &Path, records: &[TrackedIntentionRecord]) -> Result<(), ApiError> {
    std::fs::create_dir_all(root).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed creating intentions directory: {e}"),
        )
    })?;
    let bytes = serde_json::to_vec_pretty(&json!({ "items": records })).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed serializing intentions: {e}"),
        )
    })?;
    let tmp_path = root.join(format!("{ITEMS_FILE}.tmp.{}", ids::hex(6)));
    std::fs::write(&tmp_path, bytes).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed writing intentions temp file: {e}"),
        )
    })?;
    std::fs::rename(&tmp_path, root.join(ITEMS_FILE)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed committing intentions file: {e}"),
        )
    })?;
    Ok(())
}

/// Pure core logic for Host prompt-ingress intention capture and fragment grouping.
pub fn capture_into_records(
    records: &mut Vec<TrackedIntentionRecord>,
    input: &IngressCapture,
) -> CaptureOutcome {
    if !input.is_human_user {
        return CaptureOutcome::SkippedNonHuman;
    }
    let trimmed = input.text.trim();
    let cleaned = strip_attachment_paths(trimmed);
    if is_trivial_prompt(&cleaned) {
        return CaptureOutcome::SkippedTrivial;
    }
    if !input.message_id.is_empty()
        && let Some(existing) = records.iter().find(|rec| {
            rec.prompt_entries
                .iter()
                .any(|e| !e.message_id.is_empty() && e.message_id == input.message_id)
        })
    {
        return CaptureOutcome::Duplicate(existing.id.clone());
    }
    // Precision-first qualification gate runs BEFORE fragment grouping as well,
    // so Q&A, discussion, status checks, or short answers to agent questions NEVER
    // create new intentions or pollute an existing captured intention's prompt_entries.
    if !qualifies_as_intention(&cleaned, input.last_agent_message_was_question) {
        return CaptureOutcome::SkippedNonActionable;
    }

    // Group quick actionable follow-up fragments sent to the same agent while its latest
    // captured intention is still awaiting triage (`status == "captured"`).
    let candidate_idx = records
        .iter()
        .enumerate()
        .filter(|(_, rec)| {
            rec.owner_session.eq_ignore_ascii_case(&input.session) && rec.status == "captured"
        })
        .filter_map(|(idx, rec)| {
            let last_ts = rec
                .prompt_entries
                .last()
                .map(|e| e.timestamp_ms)
                .unwrap_or(rec.updated_at)
                .max(rec.updated_at);
            let within_window = input.timestamp_ms >= last_ts
                && input.timestamp_ms.saturating_sub(last_ts) <= FRAGMENT_GROUP_WINDOW_MS;
            within_window.then_some((idx, last_ts))
        })
        .max_by_key(|(_, last_ts)| *last_ts)
        .map(|(idx, _)| idx);

    if let Some(idx) = candidate_idx {
        let rec = &mut records[idx];
        if rec
            .prompt_entries
            .last()
            .is_some_and(|last| last.text == trimmed)
        {
            return CaptureOutcome::Duplicate(rec.id.clone());
        }
        rec.prompt_entries.push(PromptEntry {
            id: format!("pe-{}", ids::hex(6)),
            text: trimmed.to_string(),
            session: input.session.clone(),
            timestamp_ms: input.timestamp_ms,
            message_id: input.message_id.clone(),
        });
        if !rec.source_prompts.iter().any(|p| p == trimmed) {
            rec.source_prompts.push(trimmed.to_string());
        }
        rec.updated_at = input.timestamp_ms;
        if rec.owner_name.is_empty() && !input.owner_name.is_empty() {
            rec.owner_name = input.owner_name.clone();
        }
        return CaptureOutcome::Appended(rec.id.clone());
    }

    let id = format!("int-{}", ids::hex(6));
    let entry = PromptEntry {
        id: format!("pe-{}", ids::hex(6)),
        text: trimmed.to_string(),
        session: input.session.clone(),
        timestamp_ms: input.timestamp_ms,
        message_id: input.message_id.clone(),
    };
    let history = StatusHistoryEntry {
        status: "captured".to_string(),
        at_ms: input.timestamp_ms,
        actor: "intentions-observer".to_string(),
        note: format!("Captured from user message in {}", input.session),
    };
    records.push(TrackedIntentionRecord {
        id: id.clone(),
        title: derive_title_from_prompt(trimmed),
        summary: String::new(),
        status: "captured".to_string(),
        source_prompts: vec![trimmed.to_string()],
        prompt_entries: vec![entry],
        status_history: vec![history],
        owner_session: input.session.clone(),
        owner_name: input.owner_name.clone(),
        worker_sessions: Vec::new(),
        progress: None,
        completed_steps: 0,
        total_steps: 0,
        checkpoint: String::new(),
        evidence: Vec::new(),
        linked_plan_id: String::new(),
        superseded_by: None,
        created_at: input.timestamp_ms,
        updated_at: input.timestamp_ms,
    });
    CaptureOutcome::Created(id)
}

#[cfg(test)]
fn capture_from_ingress_at(
    root: &Path,
    input: &IngressCapture,
) -> Result<CaptureOutcome, ApiError> {
    let _guard = lock_store();
    let mut records = load_tracked_records(root, input.timestamp_ms);
    let outcome = capture_into_records(&mut records, input);
    if matches!(
        outcome,
        CaptureOutcome::Created(_) | CaptureOutcome::Appended(_)
    ) {
        save_tracked_records(root, &records)?;
    }
    Ok(outcome)
}

/// Classifies a batch of committed human messages off the async runtime and updates
/// `<root>/items.json` only when at least one message qualifies as an actionable intention.
/// Pre-filtering before acquiring `STORE_LOCK` keeps non-actionable traffic completely
/// lock-free and disk-I/O-free.
fn capture_batch_at(root: &Path, inputs: &[IngressCapture]) {
    let candidates: Vec<&IngressCapture> = inputs
        .iter()
        .filter(|input| {
            if !input.is_human_user {
                return false;
            }
            let cleaned = strip_attachment_paths(input.text.trim());
            !is_trivial_prompt(&cleaned)
                && qualifies_as_intention(&cleaned, input.last_agent_message_was_question)
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let now_ms = candidates.last().map_or(0, |input| input.timestamp_ms);
    let _guard = lock_store();
    let mut records = load_tracked_records(root, now_ms);
    let mut changed = false;
    for input in candidates {
        let outcome = capture_into_records(&mut records, input);
        if matches!(
            outcome,
            CaptureOutcome::Created(_) | CaptureOutcome::Appended(_)
        ) {
            changed = true;
        }
    }
    if changed && let Err(why) = save_tracked_records(root, &records) {
        eprintln!(
            "clarp-host: intention observer save failed: {}",
            why.message()
        );
    }
}

/// Number of committed rows read per page by the out-of-band intentions observer.
const OBSERVER_PAGE: usize = 64;
/// Maximum recently seen message keys retained by the observer for idempotent dedup.
const OBSERVER_SEEN_MAX: usize = 2_048;

#[derive(Debug, Default)]
struct ObserverCursor {
    revision: u64,
    begins_after: u64,
    last_agent_message_was_question: bool,
}

#[derive(Default)]
struct SeenMessageIds {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenMessageIds {
    fn insert(&mut self, id: String) -> bool {
        if !self.set.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > OBSERVER_SEEN_MAX {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        true
    }
}

/// Computes the highest safe revision to advance the observer cursor to without skipping
/// still-streaming (`live`) replies before they commit to the log.
fn next_cursor_revision(current: u64, page: &Page) -> u64 {
    if let Some(first_live) = page
        .entries
        .iter()
        .filter(|entry| entry.live)
        .map(|entry| entry.revision)
        .min()
    {
        let committed_before_live = page
            .entries
            .iter()
            .filter(|entry| !entry.live && entry.revision < first_live)
            .map(|entry| entry.revision)
            .max()
            .unwrap_or(0);
        current.max(committed_before_live)
    } else {
        current.max(page.latest_revision)
    }
}

/// Starts the opt-in out-of-band intentions observer task.
/// When `config.intentions_auto_capture` is `false` (default), spawns nothing and consumes
/// zero CPU, zero memory, and zero disk I/O.
pub fn run(app: &App) {
    if !app.config.intentions_auto_capture
        || !app
            .config
            .modules
            .is_enabled(crate::modules::Module::Intentions)
    {
        return;
    }
    let started_ms = app.clock.now_ms();
    let (_, events) = app.hub.subscribe(None);
    let app = app.clone();
    tokio::spawn(async move {
        Observer::new(app, started_ms).run(events).await;
    });
}

struct Observer {
    app: App,
    started_ms: i64,
    cursors: HashMap<String, ObserverCursor>,
    seen: SeenMessageIds,
}

impl Observer {
    fn new(app: App, started_ms: i64) -> Self {
        Self {
            app,
            started_ms,
            cursors: HashMap::new(),
            seen: SeenMessageIds::default(),
        }
    }

    async fn run(mut self, mut events: broadcast::Receiver<Arc<Published>>) {
        let mut dirty: HashSet<String> = HashSet::new();
        let mut sweep_all = false;
        loop {
            match events.recv().await {
                Ok(event) => Self::note_event(&event, &mut dirty),
                Err(broadcast::error::RecvError::Lagged(_)) => sweep_all = true,
                Err(broadcast::error::RecvError::Closed) => return,
            }
            // Coalesce any immediately queued hub notifications before reading conversations.
            loop {
                match events.try_recv() {
                    Ok(event) => Self::note_event(&event, &mut dirty),
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Lagged(_)) => sweep_all = true,
                    Err(broadcast::error::TryRecvError::Closed) => return,
                }
            }
            if std::mem::take(&mut sweep_all) {
                self.enqueue_awake_behind(&mut dirty);
            }
            if dirty.is_empty() {
                continue;
            }
            let pending: Vec<String> = dirty.drain().collect();
            let mut captures: Vec<IngressCapture> = Vec::new();
            for agent_id in pending {
                self.observe_agent(&agent_id, &mut captures).await;
            }
            if !captures.is_empty() {
                let root = intentions_root(&self.app);
                let _ =
                    tokio::task::spawn_blocking(move || capture_batch_at(&root, &captures)).await;
            }
        }
    }

    fn note_event(event: &Published, dirty: &mut HashSet<String>) {
        if let Some(preview) = event.preview.as_ref()
            && preview.kind == PreviewKind::TranscriptUpdated
            && !preview.agent_id.is_empty()
        {
            dirty.insert(preview.agent_id.clone());
        }
    }

    /// After a broadcast lag, marks only already-awake non-dormant agents whose head moved
    /// past our cursor. Never wakes dormant or archived agents.
    fn enqueue_awake_behind(&self, dirty: &mut HashSet<String>) {
        let directory = self.app.fleet.directory();
        for member in &directory.members {
            if member.record.deleted_at_ms.is_some()
                || member.record.archived_at_ms.is_some()
                || member.record.is_janitor
                || member.record.is_oracle_internal
                || member.agent.is_dormant()
            {
                continue;
            }
            let view = member.agent.view();
            if view.status.moved.is_some() {
                continue;
            }
            let head = view.status.head_revision;
            if head > 0
                && self
                    .cursors
                    .get(&member.record.agent_id)
                    .is_none_or(|cursor| cursor.revision < head)
            {
                dirty.insert(member.record.agent_id.clone());
            }
        }
    }

    async fn observe_agent(&mut self, agent_id: &str, captures: &mut Vec<IngressCapture>) {
        let member = {
            let directory = self.app.fleet.directory();
            directory.anyone(agent_id).cloned()
        };
        let Some(member) = member else {
            self.cursors.remove(agent_id);
            return;
        };
        if member.record.deleted_at_ms.is_some()
            || member.record.archived_at_ms.is_some()
            || member.record.is_janitor
            || member.record.is_oracle_internal
            || member.agent.is_dormant()
            || member.agent.view().status.moved.is_some()
        {
            return;
        }

        let which = Which::WithoutAutomatedOrCoordination;
        let mut cursor = match self.cursors.remove(agent_id) {
            Some(existing) => existing,
            None => {
                let Ok(page) = member.agent.tail(OBSERVER_PAGE, which).await else {
                    return;
                };
                let mut fresh = ObserverCursor {
                    revision: 0,
                    begins_after: page.begins_after,
                    last_agent_message_was_question: false,
                };
                self.process_entries(&member, &page.entries, &mut fresh, captures);
                fresh.revision = next_cursor_revision(0, &page);
                self.cursors.insert(agent_id.to_string(), fresh);
                return;
            }
        };

        loop {
            let since = cursor.revision;
            let Ok(page) = member.agent.after(since, OBSERVER_PAGE, which).await else {
                break;
            };
            if page.begins_after != cursor.begins_after || since > page.head_revision {
                let Ok(tail_page) = member.agent.tail(OBSERVER_PAGE, which).await else {
                    break;
                };
                cursor = ObserverCursor {
                    revision: 0,
                    begins_after: tail_page.begins_after,
                    last_agent_message_was_question: false,
                };
                self.process_entries(&member, &tail_page.entries, &mut cursor, captures);
                cursor.revision = next_cursor_revision(0, &tail_page);
                break;
            }
            self.process_entries(&member, &page.entries, &mut cursor, captures);
            let next_rev = next_cursor_revision(since, &page);
            cursor.revision = next_rev;
            cursor.begins_after = page.begins_after;
            if !page.has_more || next_rev <= since {
                break;
            }
        }
        self.cursors.insert(agent_id.to_string(), cursor);
    }

    fn process_entries(
        &mut self,
        member: &Member,
        entries: &[Versioned],
        cursor: &mut ObserverCursor,
        captures: &mut Vec<IngressCapture>,
    ) {
        let owner_name = if member.record.persona.is_empty() {
            member.record.session.clone()
        } else {
            member.record.persona.clone()
        };
        for version in entries {
            if version.live {
                continue;
            }
            match &version.entry {
                Entry::Reply(reply) => {
                    cursor.last_agent_message_was_question =
                        agent_message_asks_question(&reply.text);
                }
                Entry::Imported(imported) if imported.row["role"] == "assistant" => {
                    cursor.last_agent_message_was_question = imported.row["text"]
                        .as_str()
                        .is_some_and(agent_message_asks_question);
                }
                Entry::Message(message) => {
                    if version.coordination.is_some()
                        || message.unminted
                        || message.sender.is_some()
                        || !message.origin.is_user_send()
                    {
                        continue;
                    }
                    let message_id = if !message.told_id().is_empty() {
                        message.told_id().to_string()
                    } else {
                        message.id.clone()
                    };
                    let seen_key = format!("{}:{message_id}", member.record.agent_id);
                    if !self.seen.insert(seen_key) {
                        continue;
                    }
                    let last_was_question = cursor.last_agent_message_was_question;
                    cursor.last_agent_message_was_question = false;
                    if version.ts_ms < self.started_ms {
                        continue;
                    }
                    captures.push(IngressCapture {
                        text: message.text.clone(),
                        session: member.record.session.clone(),
                        owner_name: owner_name.clone(),
                        message_id,
                        timestamp_ms: version.ts_ms,
                        is_human_user: true,
                        last_agent_message_was_question: last_was_question,
                    });
                }
                _ => {}
            }
        }
    }
}

fn apply_upsert_record(
    records: &mut Vec<TrackedIntentionRecord>,
    id: &str,
    req: UpsertIntentionRequest,
    now_ms: i64,
) -> Result<String, ApiError> {
    let actor = req
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("api")
        .to_string();
    let note = req.note.as_deref().map(str::trim).unwrap_or("").to_string();
    let force_without_evidence = req.force_without_evidence.unwrap_or(false);

    if let Some(existing) = records
        .iter_mut()
        .find(|rec| rec.id.eq_ignore_ascii_case(id))
    {
        let old_status = normalize_status(&existing.status).to_string();
        let target_status = req
            .status
            .as_deref()
            .map(normalize_status)
            .unwrap_or(old_status.as_str())
            .to_string();

        // Merge incoming evidence with existing evidence before checking the evidence gate.
        let mut merged_evidence = existing.evidence.clone();
        if let Some(incoming) = req.evidence {
            merged_evidence = merge_evidence(&merged_evidence, incoming);
        }
        if let Some(incoming) = req.append_evidence {
            merged_evidence = merge_evidence(&merged_evidence, incoming);
        }

        if target_status == "done" && merged_evidence.is_empty() && !force_without_evidence {
            return Err(evidence_required_error());
        }

        if let Some(title) = req.title {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                existing.title = trimmed.to_string();
            }
        }
        if let Some(summary) = req.summary {
            existing.summary = summary.trim().to_string();
        }
        if let Some(owner_session) = req.owner_session {
            existing.owner_session = owner_session.trim().to_string();
        }
        if let Some(owner_name) = req.owner_name {
            existing.owner_name = owner_name.trim().to_string();
        }
        let default_session = existing.owner_session.clone();
        // Immutable prompt_entries: append-only, never overwrite or clear prior captured prompts.
        if let Some(entries) = req.prompt_entries {
            append_prompt_entries(
                &mut existing.prompt_entries,
                &mut existing.source_prompts,
                entries,
                &default_session,
                now_ms,
            );
        }
        if let Some(prompts) = req.source_prompts {
            append_source_prompts(
                &mut existing.prompt_entries,
                &mut existing.source_prompts,
                prompts,
                &default_session,
                now_ms,
            );
        }
        if let Some(workers) = req.worker_sessions {
            existing.worker_sessions = workers;
        }
        if let Some(progress) = req.progress {
            existing.progress = Some(clamp_progress(progress));
        }
        if let Some(done) = req.completed_steps {
            existing.completed_steps = done;
        }
        if let Some(total) = req.total_steps {
            existing.total_steps = total;
        }
        if let Some(checkpoint) = req.checkpoint {
            existing.checkpoint = checkpoint.trim().to_string();
        }
        existing.evidence = merged_evidence;
        if let Some(plan_id) = req.linked_plan_id {
            existing.linked_plan_id = plan_id.trim().to_string();
        }
        if target_status != old_status {
            let history_note = if !note.is_empty() {
                note
            } else if target_status == "done"
                && existing.evidence.is_empty()
                && force_without_evidence
            {
                "Marked done without evidence (explicit override)".to_string()
            } else {
                String::new()
            };
            existing.status = target_status.clone();
            existing.status_history.push(StatusHistoryEntry {
                status: target_status,
                at_ms: now_ms,
                actor,
                note: history_note,
            });
        }
        existing.updated_at = now_ms;
        Ok(existing.id.clone())
    } else {
        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "title is required"))?
            .to_string();
        let status = req
            .status
            .as_deref()
            .map(normalize_status)
            .unwrap_or("captured")
            .to_string();
        let mut evidence = clean_evidence(req.evidence.unwrap_or_default());
        if let Some(extra) = req.append_evidence {
            evidence = merge_evidence(&evidence, extra);
        }
        if status == "done" && evidence.is_empty() && !force_without_evidence {
            return Err(evidence_required_error());
        }
        let owner_session = req.owner_session.unwrap_or_default().trim().to_string();
        let mut prompt_entries = Vec::new();
        let mut source_prompts = Vec::new();
        if let Some(entries) = req.prompt_entries {
            append_prompt_entries(
                &mut prompt_entries,
                &mut source_prompts,
                entries,
                &owner_session,
                now_ms,
            );
        }
        if let Some(prompts) = req.source_prompts {
            append_source_prompts(
                &mut prompt_entries,
                &mut source_prompts,
                prompts,
                &owner_session,
                now_ms,
            );
        }
        let history_note = if !note.is_empty() {
            note
        } else if status == "done" && evidence.is_empty() && force_without_evidence {
            "Marked done without evidence (explicit override)".to_string()
        } else {
            String::new()
        };
        records.push(TrackedIntentionRecord {
            id: id.to_string(),
            title,
            summary: req.summary.unwrap_or_default().trim().to_string(),
            status: status.clone(),
            source_prompts,
            prompt_entries,
            status_history: vec![StatusHistoryEntry {
                status,
                at_ms: now_ms,
                actor,
                note: history_note,
            }],
            owner_session,
            owner_name: req.owner_name.unwrap_or_default().trim().to_string(),
            worker_sessions: req.worker_sessions.unwrap_or_default(),
            progress: req.progress.map(clamp_progress),
            completed_steps: req.completed_steps.unwrap_or(0),
            total_steps: req.total_steps.unwrap_or(0),
            checkpoint: req.checkpoint.unwrap_or_default().trim().to_string(),
            evidence,
            linked_plan_id: req.linked_plan_id.unwrap_or_default().trim().to_string(),
            superseded_by: None,
            created_at: now_ms,
            updated_at: now_ms,
        });
        Ok(id.to_string())
    }
}

fn apply_merge_records(
    records: &mut [TrackedIntentionRecord],
    req: &MergeIntentionsRequest,
    now_ms: i64,
) -> Result<String, ApiError> {
    let source_id = req.source_id.trim();
    let target_id = req.target_id.trim();
    if !valid_id(source_id) || !valid_id(target_id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "valid source_id and target_id are required",
        ));
    }
    if source_id.eq_ignore_ascii_case(target_id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "cannot merge an intention into itself",
        ));
    }
    let Some(source_idx) = records
        .iter()
        .position(|rec| rec.id.eq_ignore_ascii_case(source_id))
    else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "source intention not found",
        ));
    };
    let Some(target_idx) = records
        .iter()
        .position(|rec| rec.id.eq_ignore_ascii_case(target_id))
    else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "target intention not found",
        ));
    };

    let actor = req
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("api")
        .to_string();
    let note = req.note.as_deref().map(str::trim).unwrap_or("").to_string();

    let source_snapshot = records[source_idx].clone();
    let target_actual_id = records[target_idx].id.clone();

    {
        let target = &mut records[target_idx];
        let default_session = if target.owner_session.is_empty() {
            source_snapshot.owner_session.clone()
        } else {
            target.owner_session.clone()
        };
        append_prompt_entries(
            &mut target.prompt_entries,
            &mut target.source_prompts,
            source_snapshot.prompt_entries.clone(),
            &default_session,
            now_ms,
        );
        append_source_prompts(
            &mut target.prompt_entries,
            &mut target.source_prompts,
            source_snapshot.source_prompts.clone(),
            &default_session,
            now_ms,
        );
        target.evidence = merge_evidence(&target.evidence, source_snapshot.evidence.clone());
        for worker in &source_snapshot.worker_sessions {
            let w = worker.trim();
            if !w.is_empty()
                && !target
                    .worker_sessions
                    .iter()
                    .any(|cur| cur.eq_ignore_ascii_case(w))
            {
                target.worker_sessions.push(w.to_string());
            }
        }
        if target.linked_plan_id.is_empty() && !source_snapshot.linked_plan_id.is_empty() {
            target.linked_plan_id = source_snapshot.linked_plan_id.clone();
        }
        if target.checkpoint.is_empty() && !source_snapshot.checkpoint.is_empty() {
            target.checkpoint = source_snapshot.checkpoint.clone();
        }
        if source_snapshot.created_at > 0
            && (target.created_at <= 0 || source_snapshot.created_at < target.created_at)
        {
            target.created_at = source_snapshot.created_at;
        }
        target.updated_at = now_ms;
        target.status_history.push(StatusHistoryEntry {
            status: normalize_status(&target.status).to_string(),
            at_ms: now_ms,
            actor: actor.clone(),
            note: if note.is_empty() {
                format!("Merged {} into {}", source_snapshot.id, target_actual_id)
            } else {
                note
            },
        });
    }

    {
        let source = &mut records[source_idx];
        source.status = "closed".to_string();
        source.superseded_by = Some(target_actual_id.clone());
        source.updated_at = now_ms;
        source.status_history.push(StatusHistoryEntry {
            status: "closed".to_string(),
            at_ms: now_ms,
            actor,
            note: format!("Merged into {target_actual_id}"),
        });
    }

    Ok(target_actual_id)
}

#[derive(Debug, Clone)]
struct LiveGoalInfo {
    plan_id: String,
    title: String,
    status: String,
    completed_steps: usize,
    total_steps: usize,
    checkpoint: String,
    created_at: i64,
    updated_at: i64,
    owner_session: String,
    owner_name: String,
    worker_sessions: Vec<String>,
    live_state: String,
}

fn apply_promote_record(
    records: &mut Vec<TrackedIntentionRecord>,
    req: &PromoteIntentionRequest,
    live_goal: Option<&LiveGoalInfo>,
    now_ms: i64,
) -> Result<String, ApiError> {
    let projected_raw = req.projected_id.trim();
    let stripped_projected = projected_raw.strip_prefix("goal:").unwrap_or(projected_raw);
    let linked_plan_id = req
        .linked_plan_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| live_goal.map(|g| g.plan_id.as_str()))
        .or_else(|| (!stripped_projected.is_empty()).then_some(stripped_projected))
        .unwrap_or("")
        .to_string();

    // Idempotent promote: if an active/non-closed tracked intention already links
    // this plan_id, return it instead of creating a duplicate.
    if !linked_plan_id.is_empty()
        && let Some(existing) = records.iter().find(|rec| {
            rec.status != "closed"
                && !rec.linked_plan_id.is_empty()
                && rec.linked_plan_id.eq_ignore_ascii_case(&linked_plan_id)
        })
    {
        return Ok(existing.id.clone());
    }

    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.title.clone()))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "title or matching projected_id is required to promote",
            )
        })?;

    let status = if let Some(raw_status) = req.status.as_deref().filter(|s| !s.trim().is_empty()) {
        let normalized = normalize_status(raw_status);
        if normalized == "done" {
            return Err(evidence_required_error());
        }
        normalized.to_string()
    } else if live_goal.is_some_and(|g| g.status == "active") {
        "active".to_string()
    } else {
        "triaged".to_string()
    };

    let owner_session = req
        .owner_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.owner_session.clone()))
        .unwrap_or_default();
    let owner_name = req
        .owner_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.owner_name.clone()))
        .unwrap_or_default();
    let summary = req
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.checkpoint.clone()))
        .unwrap_or_default();
    let actor = req
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("promote")
        .to_string();

    let mut prompt_entries = Vec::new();
    let mut source_prompts = Vec::new();
    if let Some(prompt) = req
        .source_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        append_source_prompts(
            &mut prompt_entries,
            &mut source_prompts,
            vec![prompt.to_string()],
            &owner_session,
            now_ms,
        );
    }

    let id = format!("int-{}", ids::hex(6));
    let note = if linked_plan_id.is_empty() {
        "Promoted into tracked intention".to_string()
    } else {
        format!("Promoted from uncaptured activity {linked_plan_id}")
    };
    records.push(TrackedIntentionRecord {
        id: id.clone(),
        title,
        summary,
        status: status.clone(),
        source_prompts,
        prompt_entries,
        status_history: vec![StatusHistoryEntry {
            status,
            at_ms: now_ms,
            actor,
            note,
        }],
        owner_session,
        owner_name,
        worker_sessions: live_goal
            .map(|g| g.worker_sessions.clone())
            .unwrap_or_default(),
        progress: None,
        completed_steps: live_goal.map_or(0, |g| g.completed_steps),
        total_steps: live_goal.map_or(0, |g| g.total_steps),
        checkpoint: live_goal.map(|g| g.checkpoint.clone()).unwrap_or_default(),
        evidence: Vec::new(),
        linked_plan_id,
        superseded_by: None,
        created_at: now_ms,
        updated_at: now_ms,
    });
    Ok(id)
}

fn member_live_state(member: &Member, has_active_helper: bool) -> String {
    if member.agent.is_dormant() {
        if has_active_helper {
            return "helper_working".to_string();
        }
        if let Some(state) =
            clarp_kernel::helpers::shown_state(member.record.helper_state.as_deref(), false)
        {
            return state.to_string();
        }
        return "idle".to_string();
    }
    let view = member.agent.view();
    if view.status.live.is_some() {
        return "working".to_string();
    }
    if view.jobs.iter().any(|job| job.status.is_active()) {
        return "job_running".to_string();
    }
    if has_active_helper {
        return "helper_working".to_string();
    }
    if let Some(state) = member.shown_helper_state() {
        return state.to_string();
    }
    "idle".to_string()
}

/// Maximum number of projected `uncaptured_activity` rows returned by `GET /intentions`.
const UNCAPTURED_ACTIVITY_MAX: usize = 25;
/// Maximum title length for projected `uncaptured_activity` items in `GET /intentions`.
const UNCAPTURED_TITLE_MAX_CHARS: usize = 200;
/// Maximum summary/checkpoint snippet length for projected `uncaptured_activity` items.
const UNCAPTURED_SNIPPET_MAX_CHARS: usize = 300;

#[derive(Debug, Default, Deserialize)]
struct IntentionsQuery {
    include_uncaptured: Option<String>,
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max_chars).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
fn extract_goal_checkpoint(plan: &Value) -> (usize, usize, String) {
    let mut completed = 0usize;
    let mut total = 0usize;
    let mut active_title: Option<String> = None;
    let mut pending_title: Option<String> = None;
    let mut last_done_title: Option<String> = None;

    if let Some(items) = plan.get("items").and_then(Value::as_array) {
        for item in items {
            let status = item.get("status").and_then(Value::as_str).unwrap_or("");
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            total += 1;
            match status {
                "completed" | "done" => {
                    completed += 1;
                    if !title.is_empty() {
                        last_done_title = Some(title.to_string());
                    }
                }
                "in_progress" | "active" => {
                    if active_title.is_none() && !title.is_empty() {
                        active_title = Some(title.to_string());
                    }
                }
                _ => {
                    if pending_title.is_none() && !title.is_empty() {
                        pending_title = Some(title.to_string());
                    }
                }
            }
            if let Some(subs) = item.get("subtasks").and_then(Value::as_array) {
                for sub in subs {
                    let sub_status = sub.get("status").and_then(Value::as_str).unwrap_or("");
                    total += 1;
                    if matches!(sub_status, "completed" | "done") {
                        completed += 1;
                    }
                }
            }
        }
    }

    let checkpoint = active_title
        .map(|t| format!("In progress: {t}"))
        .or_else(|| pending_title.map(|t| format!("Next: {t}")))
        .or_else(|| last_done_title.map(|t| format!("Completed: {t}")))
        .unwrap_or_default();
    (completed, total, checkpoint)
}

/// Extracts step counts and checkpoint directly from a typed `Plan` without allocating a
/// full JSON plan DOM (skipping 200-entry goal histories, ledgers, and subgoals).
fn extract_plan_checkpoint(plan: &clarp_kernel::goals::Plan) -> (usize, usize, String) {
    let mut completed = 0usize;
    let mut total = 0usize;
    let mut active_title: Option<String> = None;
    let mut pending_title: Option<String> = None;
    let mut last_done_title: Option<String> = None;

    let mut roots: Vec<&clarp_kernel::goals::Item> = plan
        .items
        .iter()
        .filter(|item| item.parent_id.is_none())
        .collect();
    roots.sort_by_key(|item| item.position);

    for root in roots {
        let title = root.title.trim();
        total += 1;
        match root.status.as_str() {
            "completed" | "done" => {
                completed += 1;
                if !title.is_empty() {
                    last_done_title = Some(title.to_string());
                }
            }
            "in_progress" | "active" => {
                if active_title.is_none() && !title.is_empty() {
                    active_title = Some(title.to_string());
                }
            }
            _ => {
                if pending_title.is_none() && !title.is_empty() {
                    pending_title = Some(title.to_string());
                }
            }
        }
        for sub in plan
            .items
            .iter()
            .filter(|item| item.parent_id.as_deref() == Some(root.item_id.as_str()))
        {
            total += 1;
            if matches!(sub.status.as_str(), "completed" | "done") {
                completed += 1;
            }
        }
    }

    let checkpoint = active_title
        .map(|t| format!("In progress: {t}"))
        .or_else(|| pending_title.map(|t| format!("Next: {t}")))
        .or_else(|| last_done_title.map(|t| format!("Completed: {t}")))
        .unwrap_or_default();
    (completed, total, checkpoint)
}

#[derive(Debug, Clone)]
struct LiveMemberMeta {
    session: String,
    owner_name: String,
    worker_sessions: Vec<String>,
    live_state: String,
}

fn collect_fleet_live_state(
    app: &App,
    now_ms: i64,
) -> (
    HashMap<String, LiveMemberMeta>,
    HashMap<String, LiveMemberMeta>,
    BTreeMap<String, LiveGoalInfo>,
) {
    let directory = app.fleet.directory();
    let mut helpers_by_parent: HashMap<&str, Vec<&Member>> = HashMap::new();
    for member in &directory.members {
        if member.record.deleted_at_ms.is_some() {
            continue;
        }
        if let Some(parent_id) = member.record.parent_agent_id.as_deref()
            && member.record.archived_at_ms.is_none()
        {
            helpers_by_parent
                .entry(parent_id)
                .or_default()
                .push(member.as_ref());
        }
    }

    let mut meta_by_session: HashMap<String, LiveMemberMeta> = HashMap::new();
    let mut meta_by_persona: HashMap<String, LiveMemberMeta> = HashMap::new();
    let mut live_goals_by_id: BTreeMap<String, LiveGoalInfo> = BTreeMap::new();

    for member in &directory.members {
        if member.record.deleted_at_ms.is_some() {
            continue;
        }
        let children = helpers_by_parent
            .get(member.record.agent_id.as_str())
            .cloned()
            .unwrap_or_default();
        let has_active_helper = children.iter().any(|child| {
            if child.agent.is_dormant() {
                matches!(
                    clarp_kernel::helpers::shown_state(child.record.helper_state.as_deref(), false),
                    Some("running" | "working")
                )
            } else {
                child.agent.view().status.live.is_some()
                    || matches!(child.shown_helper_state(), Some("running" | "working"))
            }
        });
        let worker_sessions: Vec<String> = children
            .iter()
            .map(|child| child.record.session.clone())
            .collect();
        let live_state = member_live_state(member.as_ref(), has_active_helper);
        let owner_name = if member.record.persona.is_empty() {
            member.record.session.clone()
        } else {
            member.record.persona.clone()
        };
        let meta = LiveMemberMeta {
            session: member.record.session.clone(),
            owner_name: owner_name.clone(),
            worker_sessions: worker_sessions.clone(),
            live_state: live_state.clone(),
        };
        meta_by_session.insert(member.record.session.to_ascii_lowercase(), meta.clone());
        if !member.record.persona.is_empty() {
            meta_by_persona.insert(member.record.persona.to_ascii_lowercase(), meta);
        }

        if member.record.archived_at_ms.is_some() || member.record.is_janitor {
            continue;
        }

        let view = member.agent.view();
        let mut plans: Vec<&clarp_kernel::goals::Plan> = view.books.goals.plans().collect();
        plans.sort_by_key(|plan| std::cmp::Reverse((plan.updated_at, plan.order)));
        for plan in plans.into_iter().take(100) {
            let plan_id = plan.plan_id.trim();
            let title = plan.title.trim();
            if plan_id.is_empty() || title.is_empty() {
                continue;
            }
            let status = normalize_status(&plan.status).to_string();
            let (completed, total, checkpoint) = extract_plan_checkpoint(plan);
            live_goals_by_id.insert(
                plan_id.to_string(),
                LiveGoalInfo {
                    plan_id: plan_id.to_string(),
                    title: title.to_string(),
                    status,
                    completed_steps: completed,
                    total_steps: total,
                    checkpoint,
                    created_at: plan.created_at,
                    updated_at: plan.updated_at,
                    owner_session: member.record.session.clone(),
                    owner_name: owner_name.clone(),
                    worker_sessions: worker_sessions.clone(),
                    live_state: live_state.clone(),
                },
            );
        }

        if let Some(native_goal) = &view.native_goal {
            let public = native_goal.public();
            let objective = public
                .get("objective")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !objective.is_empty() {
                let raw_status = public
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("active");
                let status = normalize_status(raw_status).to_string();
                let created_at = public
                    .get("created_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(now_ms);
                let updated_at = public
                    .get("updated_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(created_at);
                let key = format!("native-goal:{}", member.record.agent_id);
                live_goals_by_id.insert(
                    key.clone(),
                    LiveGoalInfo {
                        plan_id: key,
                        title: objective.to_string(),
                        status,
                        completed_steps: 0,
                        total_steps: 0,
                        checkpoint: String::new(),
                        created_at,
                        updated_at,
                        owner_session: member.record.session.clone(),
                        owner_name: owner_name.clone(),
                        worker_sessions: worker_sessions.clone(),
                        live_state: live_state.clone(),
                    },
                );
            }
        }
    }

    (meta_by_session, meta_by_persona, live_goals_by_id)
}

fn summarize_payload(items: &[IntentionView], uncaptured_count: usize) -> IntentionsSummary {
    let mut summary = IntentionsSummary {
        total: items.len(),
        uncaptured_count,
        ..IntentionsSummary::default()
    };
    for item in items {
        match item.status.as_str() {
            "captured" => summary.captured += 1,
            "triaged" => summary.triaged += 1,
            "active" => summary.active += 1,
            "verify" => summary.verify += 1,
            "blocked" => summary.blocked += 1,
            "done" => summary.done += 1,
            "closed" => summary.closed += 1,
            _ => summary.captured += 1,
        }
    }
    summary.in_flight = summary.triaged + summary.active;
    summary.attention = summary.blocked + summary.verify;
    summary
}

fn assemble_payload(
    tracked: Vec<TrackedIntentionRecord>,
    meta_by_session: &HashMap<String, LiveMemberMeta>,
    meta_by_persona: &HashMap<String, LiveMemberMeta>,
    live_goals_by_id: BTreeMap<String, LiveGoalInfo>,
    now_ms: i64,
) -> IntentionsPayload {
    let mut covered_plan_ids: HashSet<String> = HashSet::new();
    let mut items: Vec<IntentionView> = Vec::with_capacity(tracked.len());

    for rec in tracked {
        let status = normalize_status(&rec.status).to_string();
        let matched_meta = (!rec.owner_session.is_empty())
            .then(|| meta_by_session.get(&rec.owner_session.to_ascii_lowercase()))
            .flatten()
            .or_else(|| {
                (!rec.owner_name.is_empty())
                    .then(|| meta_by_persona.get(&rec.owner_name.to_ascii_lowercase()))
                    .flatten()
            });

        let mut owner_session = rec.owner_session.clone();
        let mut owner_name = rec.owner_name.clone();
        let mut worker_sessions = rec.worker_sessions.clone();
        let mut live_state = "idle".to_string();

        if let Some(meta) = matched_meta {
            owner_session = meta.session.clone();
            if owner_name.is_empty() {
                owner_name = meta.owner_name.clone();
            }
            live_state = meta.live_state.clone();
            if worker_sessions.is_empty() && !matches!(status.as_str(), "done" | "closed") {
                for worker in &meta.worker_sessions {
                    if !worker_sessions.contains(worker) {
                        worker_sessions.push(worker.clone());
                    }
                }
            }
        }

        let mut completed_steps = rec.completed_steps;
        let mut total_steps = rec.total_steps;
        let mut checkpoint = rec.checkpoint.clone();
        let mut updated_at = rec.updated_at;

        if !rec.linked_plan_id.is_empty()
            && let Some(live_goal) = live_goals_by_id.get(&rec.linked_plan_id)
        {
            if status != "closed" {
                covered_plan_ids.insert(rec.linked_plan_id.clone());
            }
            if live_goal.total_steps > 0 {
                completed_steps = live_goal.completed_steps;
                total_steps = live_goal.total_steps;
            }
            if !live_goal.checkpoint.is_empty()
                && (checkpoint.is_empty() || live_goal.updated_at >= rec.updated_at)
            {
                checkpoint = live_goal.checkpoint.clone();
            }
            updated_at = updated_at.max(live_goal.updated_at);
            if live_state == "idle" {
                live_state = live_goal.live_state.clone();
            }
            if worker_sessions.is_empty() && !matches!(status.as_str(), "done" | "closed") {
                for worker in &live_goal.worker_sessions {
                    if !worker_sessions.contains(worker) {
                        worker_sessions.push(worker.clone());
                    }
                }
            }
        }

        let progress = compute_progress(
            &status,
            completed_steps,
            total_steps,
            rec.progress,
            !rec.evidence.is_empty(),
        );

        items.push(IntentionView {
            id: rec.id,
            title: rec.title,
            summary: rec.summary,
            status,
            source: "tracked".to_string(),
            source_prompts: rec.source_prompts,
            prompt_entries: rec.prompt_entries,
            status_history: rec.status_history,
            owner_session,
            owner_name,
            worker_sessions,
            live_state,
            progress,
            completed_steps,
            total_steps,
            checkpoint,
            evidence: rec.evidence,
            linked_plan_id: rec.linked_plan_id,
            superseded_by: rec.superseded_by,
            created_at: rec.created_at,
            updated_at,
        });
    }

    let mut uncaptured_activity: Vec<IntentionView> = Vec::new();
    for goal in live_goals_by_id.into_values() {
        if covered_plan_ids.contains(&goal.plan_id) {
            continue;
        }
        let progress = compute_progress(
            &goal.status,
            goal.completed_steps,
            goal.total_steps,
            None,
            false,
        );
        uncaptured_activity.push(IntentionView {
            id: format!("goal:{}", goal.plan_id),
            title: goal.title,
            summary: goal.checkpoint.clone(),
            status: goal.status,
            source: "projected".to_string(),
            source_prompts: Vec::new(),
            prompt_entries: Vec::new(),
            status_history: Vec::new(),
            owner_session: goal.owner_session,
            owner_name: goal.owner_name,
            worker_sessions: goal.worker_sessions,
            live_state: goal.live_state,
            progress,
            completed_steps: goal.completed_steps,
            total_steps: goal.total_steps,
            checkpoint: goal.checkpoint,
            evidence: Vec::new(),
            linked_plan_id: goal.plan_id,
            superseded_by: None,
            created_at: goal.created_at,
            updated_at: goal.updated_at,
        });
    }

    let sort_views = |list: &mut [IntentionView]| {
        list.sort_by(|a, b| {
            status_rank(&a.status)
                .cmp(&status_rank(&b.status))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
    };
    sort_views(&mut items);
    sort_views(&mut uncaptured_activity);

    let summary = summarize_payload(&items, uncaptured_activity.len());
    IntentionsPayload {
        items,
        uncaptured_activity,
        summary,
        updated_at: now_ms,
    }
}

fn build_intentions_payload(app: &App) -> IntentionsPayload {
    let now_ms = app.clock.now_ms();
    let root = intentions_root(app);
    let tracked = {
        let _guard = lock_store();
        load_tracked_records(&root, now_ms)
    };
    let (meta_by_session, meta_by_persona, live_goals_by_id) =
        collect_fleet_live_state(app, now_ms);
    assemble_payload(
        tracked,
        &meta_by_session,
        &meta_by_persona,
        live_goals_by_id,
        now_ms,
    )
}

fn find_intention_view(app: &App, id: &str) -> Option<IntentionView> {
    let payload = build_intentions_payload(app);
    payload
        .items
        .into_iter()
        .chain(payload.uncaptured_activity)
        .find(|item| item.id.eq_ignore_ascii_case(id))
}

/// `GET /intentions` — list tracked intentions, bounded uncaptured activity, and summary.
/// Pass `?include_uncaptured=false` (or `0`) to omit projected `uncaptured_activity` rows.
async fn list_intentions(
    State(app): State<App>,
    Query(query): Query<IntentionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let include_uncaptured = !query
        .include_uncaptured
        .as_deref()
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    let mut payload = build_intentions_payload(&app);
    if !include_uncaptured {
        payload.uncaptured_activity.clear();
    } else {
        payload
            .uncaptured_activity
            .truncate(UNCAPTURED_ACTIVITY_MAX);
        for item in &mut payload.uncaptured_activity {
            item.title = clip_chars(&item.title, UNCAPTURED_TITLE_MAX_CHARS);
            item.summary = clip_chars(&item.summary, UNCAPTURED_SNIPPET_MAX_CHARS);
            item.checkpoint = clip_chars(&item.checkpoint, UNCAPTURED_SNIPPET_MAX_CHARS);
        }
    }
    Ok(Json(json!(payload)))
}

/// `GET /intentions/{id}` — load a single intention by id.
async fn get_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let Some(found) = find_intention_view(&app, trimmed) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "intention not found"));
    };
    Ok(Json(json!(found)))
}

/// `PUT /intentions/{id}` — create or update a tracked intention.
async fn put_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = id.trim().to_string();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let req: UpsertIntentionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;

    let now_ms = app.clock.now_ms();
    let root = intentions_root(&app);
    let saved_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let saved_id = apply_upsert_record(&mut records, &id, req, now_ms)?;
        save_tracked_records(&root, &records)?;
        saved_id
    };

    get_intention(State(app), AxumPath(saved_id)).await
}

fn delete_record(records: &mut Vec<TrackedIntentionRecord>, id: &str) -> Result<String, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let Some(pos) = records
        .iter()
        .position(|rec| rec.id.eq_ignore_ascii_case(trimmed))
    else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "intention not found"));
    };
    let removed = records.remove(pos);
    Ok(removed.id)
}

/// `DELETE /intentions/{id}` — delete a tracked intention.
async fn delete_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let now_ms = app.clock.now_ms();
    let root = intentions_root(&app);
    let removed_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let removed_id = delete_record(&mut records, trimmed)?;
        save_tracked_records(&root, &records)?;
        removed_id
    };
    Ok(Json(json!({ "ok": true, "id": removed_id })))
}

/// `POST /intentions/merge` — merge source intention into target intention.
async fn merge_intentions(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let req: MergeIntentionsRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let now_ms = app.clock.now_ms();
    let root = intentions_root(&app);
    let target_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let target_id = apply_merge_records(&mut records, &req, now_ms)?;
        save_tracked_records(&root, &records)?;
        target_id
    };
    get_intention(State(app), AxumPath(target_id)).await
}

/// `POST /intentions/promote` — promote an uncaptured live goal/plan into a tracked intention.
async fn promote_intention(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let req: PromoteIntentionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let now_ms = app.clock.now_ms();
    let (_, _, live_goals) = collect_fleet_live_state(&app, now_ms);
    let projected_raw = req.projected_id.trim();
    let stripped = projected_raw.strip_prefix("goal:").unwrap_or(projected_raw);
    let matched_goal = req
        .linked_plan_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|plan_id| live_goals.get(plan_id))
        .or_else(|| {
            (!stripped.is_empty())
                .then(|| live_goals.get(stripped))
                .flatten()
        })
        .or_else(|| {
            (!projected_raw.is_empty())
                .then(|| live_goals.get(projected_raw))
                .flatten()
        });

    let root = intentions_root(&app);
    let promoted_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let promoted_id = apply_promote_record(&mut records, &req, matched_goal, now_ms)?;
        save_tracked_records(&root, &records)?;
        promoted_id
    };
    get_intention(State(app), AxumPath(promoted_id)).await
}

/// `POST /intentions/import` — explicitly merge tracked intentions from canonical JSON or register JSON.
async fn import_intentions(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let now_ms = app.clock.now_ms();
    let incoming = parse_import_payload(&body, now_ms)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let root = intentions_root(&app);
    {
        let _guard = lock_store();
        let mut existing = load_tracked_records(&root, now_ms);
        let mut by_key: BTreeMap<String, TrackedIntentionRecord> = BTreeMap::new();
        for rec in existing.drain(..) {
            by_key.insert(rec.id.to_ascii_lowercase(), rec);
        }
        for rec in incoming {
            let key = rec.id.to_ascii_lowercase();
            if let Some(prev) = by_key.get_mut(&key) {
                let default_session = if prev.owner_session.is_empty() {
                    rec.owner_session.clone()
                } else {
                    prev.owner_session.clone()
                };
                append_prompt_entries(
                    &mut prev.prompt_entries,
                    &mut prev.source_prompts,
                    rec.prompt_entries,
                    &default_session,
                    now_ms,
                );
                append_source_prompts(
                    &mut prev.prompt_entries,
                    &mut prev.source_prompts,
                    rec.source_prompts,
                    &default_session,
                    now_ms,
                );
                prev.evidence = merge_evidence(&prev.evidence, rec.evidence);
                if !rec.title.is_empty() {
                    prev.title = rec.title;
                }
                if !rec.summary.is_empty() {
                    prev.summary = rec.summary;
                }
                if !rec.checkpoint.is_empty() {
                    prev.checkpoint = rec.checkpoint;
                }
                if !rec.owner_session.is_empty() {
                    prev.owner_session = rec.owner_session;
                }
                if !rec.owner_name.is_empty() {
                    prev.owner_name = rec.owner_name;
                }
                if !rec.linked_plan_id.is_empty() {
                    prev.linked_plan_id = rec.linked_plan_id;
                }
                let next_status = normalize_status(&rec.status).to_string();
                if next_status != prev.status {
                    prev.status = next_status.clone();
                    prev.status_history.push(StatusHistoryEntry {
                        status: next_status,
                        at_ms: now_ms,
                        actor: "import".to_string(),
                        note: "Updated via import".to_string(),
                    });
                }
                prev.updated_at = now_ms;
            } else {
                by_key.insert(key, rec);
            }
        }
        let merged: Vec<TrackedIntentionRecord> = by_key.into_values().collect();
        save_tracked_records(&root, &merged)?;
    }
    list_intentions(State(app), Query(IntentionsQuery::default())).await
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/intentions", get(list_intentions))
        .route("/intentions/import", post(import_intentions))
        .route("/intentions/merge", post(merge_intentions))
        .route("/intentions/promote", post(promote_intention))
        .route(
            "/intentions/{id}",
            get(get_intention)
                .put(put_intention)
                .delete(delete_intention),
        )
}

/// `clarp-admin intention ...` CLI subcommands for agents and operators.
pub(crate) async fn run_cli(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let Some((cmd, rest)) = args.split_first() else {
        return ToolAnswer::said(
            2,
            "usage: clarp-admin intention {list,get,triage,checkpoint,complete,merge,promote,delete,dismiss} ...",
        );
    };

    let token = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map_or("", String::as_str);
    let actor = match crate::turn_identity::caller(app, token).await {
        Ok(Some(member)) => format!("agent:{}", member.record.session),
        Ok(None) => "administrator".to_string(),
        Err(_) => return ToolAnswer::said(1, crate::turn_identity::UNAVAILABLE),
    };

    let now_ms = app.clock.now_ms();
    let root = intentions_root(app);

    let print_json = |value: &Value| {
        ToolAnswer::printed(0, serde_json::to_string_pretty(value).unwrap_or_default())
    };

    match cmd.as_str() {
        "list" => {
            let parsed = match parse(rest, &["--status", "--owner"], &[], &[]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention list: {why}"));
                }
            };
            let mut payload = build_intentions_payload(app);
            if let Some(status_filter) = parsed.option("--status") {
                let want = normalize_status(status_filter);
                payload.items.retain(|item| item.status == want);
            }
            if let Some(owner_filter) = parsed.option("--owner") {
                let want = owner_filter.trim();
                payload.items.retain(|item| {
                    item.owner_session.eq_ignore_ascii_case(want)
                        || item.owner_name.eq_ignore_ascii_case(want)
                });
            }
            payload.summary = summarize_payload(&payload.items, payload.uncaptured_activity.len());
            print_json(&json!(payload))
        }
        "get" => {
            let parsed = match parse(rest, &[], &[], &["id"]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention get: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(2, "clarp-admin intention get: invalid intention id");
            }
            match find_intention_view(app, id) {
                Some(view) => print_json(&json!(view)),
                None => ToolAnswer::said(1, format!("clarp-admin intention get: {id} not found")),
            }
        }
        "triage" => {
            let parsed = match parse(
                rest,
                &[
                    "--owner",
                    "--plan",
                    "--title",
                    "--summary",
                    "--status",
                    "--note",
                ],
                &[],
                &["id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention triage: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(2, "clarp-admin intention triage: invalid intention id");
            }
            let req = UpsertIntentionRequest {
                title: parsed.option("--title").map(str::to_string),
                summary: parsed.option("--summary").map(str::to_string),
                status: Some(parsed.option("--status").unwrap_or("triaged").to_string()),
                owner_session: parsed.option("--owner").map(str::to_string),
                linked_plan_id: parsed.option("--plan").map(str::to_string),
                actor: Some(actor),
                note: parsed.option("--note").map(str::to_string),
                ..UpsertIntentionRequest::default()
            };
            let saved = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_upsert_record(&mut records, id, req, now_ms)
                    .and_then(|saved_id| save_tracked_records(&root, &records).map(|()| saved_id))
            };
            match saved {
                Ok(saved_id) => match find_intention_view(app, &saved_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "intention saved but could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention triage: {}", why.message()),
                ),
            }
        }
        "checkpoint" => {
            let parsed = match parse(
                rest,
                &[
                    "--text",
                    "--status",
                    "--completed",
                    "--total",
                    "--progress",
                    "--worker",
                    "--evidence-kind",
                    "--evidence-label",
                    "--evidence-target",
                    "--note",
                ],
                &[],
                &["id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention checkpoint: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(
                    2,
                    "clarp-admin intention checkpoint: invalid intention id",
                );
            }
            let Some(text) = parsed.option("--text").filter(|s| !s.trim().is_empty()) else {
                return ToolAnswer::said(2, "clarp-admin intention checkpoint: --text is required");
            };
            let completed_steps = match parsed.option("--completed") {
                Some(raw) => match raw.trim().parse::<usize>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        return ToolAnswer::said(
                            2,
                            "clarp-admin intention checkpoint: --completed must be a non-negative integer",
                        );
                    }
                },
                None => None,
            };
            let total_steps = match parsed.option("--total") {
                Some(raw) => match raw.trim().parse::<usize>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        return ToolAnswer::said(
                            2,
                            "clarp-admin intention checkpoint: --total must be a non-negative integer",
                        );
                    }
                },
                None => None,
            };
            let progress = match parsed.option("--progress") {
                Some(raw) => match raw.trim().parse::<f64>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        return ToolAnswer::said(
                            2,
                            "clarp-admin intention checkpoint: --progress must be a number",
                        );
                    }
                },
                None => None,
            };
            let append_evidence = match (
                parsed.option("--evidence-label"),
                parsed.option("--evidence-target"),
            ) {
                (None, None) => None,
                (label, target) => Some(vec![IntentionEvidence {
                    kind: parsed
                        .option("--evidence-kind")
                        .unwrap_or("note")
                        .to_string(),
                    label: label.unwrap_or("").to_string(),
                    target: target.unwrap_or("").to_string(),
                }]),
            };
            let worker_to_add = parsed
                .option("--worker")
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let saved = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                let worker_sessions = worker_to_add.map(|worker| {
                    let mut list = records
                        .iter()
                        .find(|rec| rec.id.eq_ignore_ascii_case(id))
                        .map(|rec| rec.worker_sessions.clone())
                        .unwrap_or_default();
                    if !list.iter().any(|cur| cur.eq_ignore_ascii_case(worker)) {
                        list.push(worker.to_string());
                    }
                    list
                });
                let req = UpsertIntentionRequest {
                    checkpoint: Some(text.to_string()),
                    status: parsed.option("--status").map(str::to_string),
                    completed_steps,
                    total_steps,
                    progress,
                    worker_sessions,
                    append_evidence,
                    actor: Some(actor),
                    note: parsed.option("--note").map(str::to_string),
                    ..UpsertIntentionRequest::default()
                };
                apply_upsert_record(&mut records, id, req, now_ms)
                    .and_then(|saved_id| save_tracked_records(&root, &records).map(|()| saved_id))
            };
            match saved {
                Ok(saved_id) => match find_intention_view(app, &saved_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "intention saved but could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention checkpoint: {}", why.message()),
                ),
            }
        }
        "complete" => {
            let parsed = match parse(
                rest,
                &[
                    "--evidence-kind",
                    "--evidence-label",
                    "--evidence-target",
                    "--checkpoint",
                    "--note",
                ],
                &["--force-without-evidence"],
                &["id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention complete: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(2, "clarp-admin intention complete: invalid intention id");
            }
            let append_evidence = match (
                parsed.option("--evidence-label"),
                parsed.option("--evidence-target"),
            ) {
                (None, None) => None,
                (label, target) => Some(vec![IntentionEvidence {
                    kind: parsed
                        .option("--evidence-kind")
                        .unwrap_or("note")
                        .to_string(),
                    label: label.unwrap_or("").to_string(),
                    target: target.unwrap_or("").to_string(),
                }]),
            };
            let req = UpsertIntentionRequest {
                status: Some("done".to_string()),
                checkpoint: parsed.option("--checkpoint").map(str::to_string),
                append_evidence,
                actor: Some(actor),
                note: parsed.option("--note").map(str::to_string),
                force_without_evidence: Some(parsed.flags.contains("--force-without-evidence")),
                ..UpsertIntentionRequest::default()
            };
            let saved = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_upsert_record(&mut records, id, req, now_ms)
                    .and_then(|saved_id| save_tracked_records(&root, &records).map(|()| saved_id))
            };
            match saved {
                Ok(saved_id) => match find_intention_view(app, &saved_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "intention saved but could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention complete: {}", why.message()),
                ),
            }
        }
        "merge" => {
            let parsed = match parse(rest, &["--source", "--target", "--note"], &[], &[]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention merge: {why}"));
                }
            };
            let Some(source_id) = parsed.option("--source") else {
                return ToolAnswer::said(2, "clarp-admin intention merge: --source is required");
            };
            let Some(target_id) = parsed.option("--target") else {
                return ToolAnswer::said(2, "clarp-admin intention merge: --target is required");
            };
            let req = MergeIntentionsRequest {
                source_id: source_id.to_string(),
                target_id: target_id.to_string(),
                actor: Some(actor),
                note: parsed.option("--note").map(str::to_string),
            };
            let merged = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_merge_records(&mut records, &req, now_ms)
                    .and_then(|target| save_tracked_records(&root, &records).map(|()| target))
            };
            match merged {
                Ok(target) => match find_intention_view(app, &target) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "merged intention could not be reloaded"),
                },
                Err(why) => {
                    ToolAnswer::said(1, format!("clarp-admin intention merge: {}", why.message()))
                }
            }
        }
        "promote" => {
            let parsed = match parse(
                rest,
                &["--title", "--owner", "--plan", "--prompt", "--status"],
                &[],
                &["projected_id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention promote: {why}"));
                }
            };
            let projected_id = parsed.positional.first().map_or("", String::as_str).trim();
            let req = PromoteIntentionRequest {
                projected_id: projected_id.to_string(),
                title: parsed.option("--title").map(str::to_string),
                owner_session: parsed.option("--owner").map(str::to_string),
                linked_plan_id: parsed.option("--plan").map(str::to_string),
                source_prompt: parsed.option("--prompt").map(str::to_string),
                status: parsed.option("--status").map(str::to_string),
                actor: Some(actor),
                ..PromoteIntentionRequest::default()
            };
            let (_, _, live_goals) = collect_fleet_live_state(app, now_ms);
            let stripped = projected_id.strip_prefix("goal:").unwrap_or(projected_id);
            let matched_goal = req
                .linked_plan_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|plan_id| live_goals.get(plan_id))
                .or_else(|| {
                    (!stripped.is_empty())
                        .then(|| live_goals.get(stripped))
                        .flatten()
                })
                .or_else(|| {
                    (!projected_id.is_empty())
                        .then(|| live_goals.get(projected_id))
                        .flatten()
                });
            let promoted = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_promote_record(&mut records, &req, matched_goal, now_ms).and_then(
                    |promoted_id| save_tracked_records(&root, &records).map(|()| promoted_id),
                )
            };
            match promoted {
                Ok(promoted_id) => match find_intention_view(app, &promoted_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "promoted intention could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention promote: {}", why.message()),
                ),
            }
        }
        "delete" | "dismiss" => {
            let parsed = match parse(rest, &[], &[], &["id"]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention {cmd}: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(
                    2,
                    format!("clarp-admin intention {cmd}: invalid intention id"),
                );
            }
            let deleted = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                delete_record(&mut records, id).and_then(|removed_id| {
                    save_tracked_records(&root, &records).map(|()| removed_id)
                })
            };
            match deleted {
                Ok(removed_id) => print_json(&json!({ "ok": true, "id": removed_id })),
                Err(why) => {
                    ToolAnswer::said(1, format!("clarp-admin intention {cmd}: {}", why.message()))
                }
            }
        }
        other => ToolAnswer::said(
            2,
            format!(
                "clarp-admin intention: unknown command '{other}' (choose from list, get, triage, checkpoint, complete, merge, promote, delete, dismiss)"
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("clarp-intentions-{label}-{}", ids::hex(6)));
            if let Err(err) = std::fs::create_dir_all(&path) {
                panic!("failed creating temp dir {}: {err}", path.display());
            }
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validates_ids_and_normalizes_canonical_and_legacy_statuses() {
        assert!(valid_id("NF-68"));
        assert!(valid_id("int-a1b2c3"));
        assert!(valid_id("goal:plan-123"));
        assert!(valid_id("item_2.0"));
        assert!(!valid_id(""));
        assert!(!valid_id("../escape"));
        assert!(!valid_id("has/slash"));

        assert_eq!(normalize_status("captured"), "captured");
        assert_eq!(normalize_status("OPEN"), "captured");
        assert_eq!(normalize_status("unknown-status"), "captured");
        assert_eq!(normalize_status("triaged"), "triaged");
        assert_eq!(normalize_status("ACTIVE"), "active");
        assert_eq!(normalize_status("PARTIAL"), "active");
        assert_eq!(normalize_status("VERIFY"), "verify");
        assert_eq!(normalize_status("BLOCKED"), "blocked");
        assert_eq!(normalize_status("DONE"), "done");
        assert_eq!(normalize_status("ANSWERED"), "done");
        assert_eq!(normalize_status("CLOSED_SUPERSEDED"), "closed");
    }

    #[test]
    fn ingress_capture_skips_non_human_and_trivial_acks_and_groups_quick_fragments() {
        let mut records = Vec::new();
        let t0 = 1_764_930_000_000_i64;

        // 1. Agent-to-agent / scheduled / helper report messages MUST be skipped.
        let agent_msg = IngressCapture {
            text: "Helper report: finished NF-68 draft".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-agent-1".to_string(),
            timestamp_ms: t0,
            is_human_user: false,
            last_agent_message_was_question: false,
        };
        assert_eq!(
            capture_into_records(&mut records, &agent_msg),
            CaptureOutcome::SkippedNonHuman
        );
        assert!(records.is_empty());

        // 2. Trivial acknowledgements and emoji-only messages MUST be skipped.
        for trivial in [
            "", "   ", "ok", "OK!", "yes", "thanks!", "👍", "takk", "/compact",
        ] {
            let ack = IngressCapture {
                text: trivial.to_string(),
                session: "neon-fixer".to_string(),
                owner_name: "Neon Fixer".to_string(),
                message_id: format!("msg-ack-{trivial}"),
                timestamp_ms: t0 + 1_000,
                is_human_user: true,
                last_agent_message_was_question: false,
            };
            assert_eq!(
                capture_into_records(&mut records, &ack),
                CaptureOutcome::SkippedTrivial,
                "expected '{trivial}' to be skipped"
            );
        }
        assert!(records.is_empty());

        // 3. Substantive human demand creates a durable captured intention.
        let first = IngressCapture {
            text: "Make intentions first-class saved entities with evidence-gated completion"
                .to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-1".to_string(),
            timestamp_ms: t0 + 5_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let CaptureOutcome::Created(first_id) = capture_into_records(&mut records, &first) else {
            panic!("expected first substantive message to create an intention");
        };
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "captured");
        assert_eq!(records[0].owner_session, "neon-fixer");
        assert_eq!(records[0].prompt_entries.len(), 1);
        assert_eq!(records[0].prompt_entries[0].message_id, "msg-1");
        assert_eq!(records[0].status_history.len(), 1);
        assert_eq!(records[0].status_history[0].status, "captured");
        assert_eq!(records[0].status_history[0].actor, "intentions-observer");
        assert_eq!(records[0].progress, None);

        // 4. Duplicate message_id is ignored cleanly.
        assert_eq!(
            capture_into_records(&mut records, &first),
            CaptureOutcome::Duplicate(first_id.clone())
        );
        assert_eq!(records[0].prompt_entries.len(), 1);

        // 5. Quick follow-up fragment within 3 minutes attaches as a second immutable prompt_entry.
        let followup = IngressCapture {
            text: "Also stop mixing unlinked goals into the main list".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-2".to_string(),
            timestamp_ms: t0 + 65_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        assert_eq!(
            capture_into_records(&mut records, &followup),
            CaptureOutcome::Appended(first_id.clone())
        );
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].prompt_entries.len(), 2);
        assert_eq!(records[0].prompt_entries[0].message_id, "msg-1");
        assert_eq!(records[0].prompt_entries[1].message_id, "msg-2");
        assert_eq!(records[0].source_prompts.len(), 2);

        // 6. Message to a DIFFERENT agent does NOT group into neon-fixer's intention.
        let other_agent = IngressCapture {
            text: "Check the iOS TestFlight crash log".to_string(),
            session: "chopin".to_string(),
            owner_name: "Chopin".to_string(),
            message_id: "msg-3".to_string(),
            timestamp_ms: t0 + 70_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let CaptureOutcome::Created(other_id) = capture_into_records(&mut records, &other_agent)
        else {
            panic!("expected message to another agent to create a separate intention");
        };
        assert_ne!(other_id, first_id);
        assert_eq!(records.len(), 2);

        // 7. Follow-up after window expires (> 3 minutes) creates a new intention.
        let later = IngressCapture {
            text: "Fix Quick Chat close button on iOS".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-4".to_string(),
            timestamp_ms: t0 + 65_000 + FRAGMENT_GROUP_WINDOW_MS + 1_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let CaptureOutcome::Created(later_id) = capture_into_records(&mut records, &later) else {
            panic!("expected message after fragment window to create a new intention");
        };
        assert_ne!(later_id, first_id);
        assert_eq!(records.len(), 3);
    }

    #[test]
    fn lifecycle_status_history_immutable_prompts_and_evidence_gate() {
        let mut records = Vec::new();
        let t0 = 1_764_930_000_000_i64;
        let captured = IngressCapture {
            text: "Fix Settings navigation bug".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-nav-1".to_string(),
            timestamp_ms: t0,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let CaptureOutcome::Created(id) = capture_into_records(&mut records, &captured) else {
            panic!("capture should create intention");
        };
        let original_prompt_id = records[0].prompt_entries[0].id.clone();

        // Attempt to overwrite/clear prompt_entries and source_prompts via PUT: originals MUST survive.
        let triage_req = UpsertIntentionRequest {
            status: Some("triaged".to_string()),
            linked_plan_id: Some("plan-nav".to_string()),
            prompt_entries: Some(vec![PromptEntry {
                id: original_prompt_id.clone(),
                text: "TAMPERED TEXT".to_string(),
                session: "neon-fixer".to_string(),
                timestamp_ms: t0 + 10_000,
                message_id: "msg-nav-1".to_string(),
            }]),
            source_prompts: Some(vec!["Follow-up detail".to_string()]),
            actor: Some("agent:neon-fixer".to_string()),
            note: Some("Triaged and linked plan".to_string()),
            ..UpsertIntentionRequest::default()
        };
        let Ok(_) = apply_upsert_record(&mut records, &id, triage_req, t0 + 10_000) else {
            panic!("triage update should succeed");
        };
        assert_eq!(records[0].status, "triaged");
        assert_eq!(records[0].status_history.len(), 2);
        assert_eq!(records[0].status_history[1].status, "triaged");
        assert_eq!(records[0].status_history[1].actor, "agent:neon-fixer");
        assert_eq!(
            records[0].prompt_entries[0].text,
            "Fix Settings navigation bug"
        );
        assert_eq!(records[0].prompt_entries.len(), 2);
        assert_eq!(records[0].prompt_entries[1].text, "Follow-up detail");

        // Evidence gate: marking done WITHOUT evidence MUST fail with 400.
        let bad_done = UpsertIntentionRequest {
            status: Some("done".to_string()),
            actor: Some("agent:neon-fixer".to_string()),
            ..UpsertIntentionRequest::default()
        };
        let Err(err) = apply_upsert_record(&mut records, &id, bad_done, t0 + 20_000) else {
            panic!("marking done without evidence should be rejected");
        };
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert!(
            err.message()
                .contains("Cannot mark intention done without attached evidence")
        );
        assert_eq!(records[0].status, "triaged");
        assert_eq!(records[0].status_history.len(), 2);

        // Evidence gate: marking done WITH evidence succeeds.
        let good_done = UpsertIntentionRequest {
            status: Some("done".to_string()),
            evidence: Some(vec![IntentionEvidence {
                kind: "commit".to_string(),
                label: "abc1234".to_string(),
                target: "https://github.com/Maxteabag/clarp-ios/commit/abc1234".to_string(),
            }]),
            actor: Some("agent:neon-fixer".to_string()),
            note: Some("Verified on simulator".to_string()),
            ..UpsertIntentionRequest::default()
        };
        let Ok(_) = apply_upsert_record(&mut records, &id, good_done, t0 + 30_000) else {
            panic!("marking done with evidence should succeed");
        };
        assert_eq!(records[0].status, "done");
        assert_eq!(records[0].evidence.len(), 1);
        assert_eq!(records[0].status_history.len(), 3);
        assert_eq!(records[0].status_history[2].status, "done");

        // Explicit force_without_evidence override is allowed on a fresh intention.
        let force_req = UpsertIntentionRequest {
            title: Some("Quick verbal question".to_string()),
            status: Some("done".to_string()),
            force_without_evidence: Some(true),
            actor: Some("owner".to_string()),
            ..UpsertIntentionRequest::default()
        };
        let Ok(_) = apply_upsert_record(&mut records, "int-force-1", force_req, t0 + 40_000) else {
            panic!("force_without_evidence should allow done without evidence");
        };
        assert_eq!(records[1].status, "done");
        assert!(records[1].evidence.is_empty());
    }

    #[test]
    fn never_fabricates_progress_from_status() {
        for status in [
            "captured", "triaged", "active", "verify", "blocked", "closed",
        ] {
            assert_eq!(
                compute_progress(status, 0, 0, None, false),
                None,
                "status '{status}' must not fabricate progress when total_steps == 0"
            );
        }
        // Done without evidence has no fabricated progress unless steps/explicit progress exist.
        assert_eq!(compute_progress("done", 0, 0, None, false), None);
        // Done WITH evidence is 1.0.
        assert_eq!(compute_progress("done", 0, 0, None, true), Some(1.0));
        // Real steps yield real ratio (including 0/4 = 0.0).
        assert_eq!(compute_progress("active", 0, 4, None, false), Some(0.0));
        assert_eq!(compute_progress("active", 2, 4, None, false), Some(0.5));
        // Explicit recorded progress is respected and clamped.
        assert_eq!(
            compute_progress("active", 0, 0, Some(0.42), false),
            Some(0.42)
        );
        assert_eq!(
            compute_progress("active", 0, 0, Some(1.8), false),
            Some(1.0)
        );
    }

    #[test]
    fn separates_tracked_items_from_uncaptured_activity_and_computes_accurate_summary() {
        let now_ms = 1_764_930_500_000_i64;
        let tracked = vec![
            TrackedIntentionRecord {
                id: "int-linked".to_string(),
                title: "Linked intention".to_string(),
                status: "active".to_string(),
                owner_session: "neon-fixer".to_string(),
                owner_name: "Neon Fixer".to_string(),
                linked_plan_id: "plan-1".to_string(),
                created_at: now_ms - 10_000,
                updated_at: now_ms - 5_000,
                ..TrackedIntentionRecord::default()
            },
            TrackedIntentionRecord {
                id: "int-captured".to_string(),
                title: "Freshly captured demand".to_string(),
                status: "captured".to_string(),
                owner_session: "neon-fixer".to_string(),
                created_at: now_ms - 2_000,
                updated_at: now_ms - 2_000,
                ..TrackedIntentionRecord::default()
            },
            TrackedIntentionRecord {
                id: "int-blocked".to_string(),
                title: "Waiting on user".to_string(),
                status: "blocked".to_string(),
                owner_session: "neon-fixer".to_string(),
                created_at: now_ms - 3_000,
                updated_at: now_ms - 3_000,
                ..TrackedIntentionRecord::default()
            },
            TrackedIntentionRecord {
                id: "int-verify".to_string(),
                title: "Ready to verify".to_string(),
                status: "verify".to_string(),
                owner_session: "neon-fixer".to_string(),
                created_at: now_ms - 4_000,
                updated_at: now_ms - 4_000,
                ..TrackedIntentionRecord::default()
            },
        ];

        let mut live_goals = BTreeMap::new();
        live_goals.insert(
            "plan-1".to_string(),
            LiveGoalInfo {
                plan_id: "plan-1".to_string(),
                title: "Linked goal".to_string(),
                status: "active".to_string(),
                completed_steps: 3,
                total_steps: 4,
                checkpoint: "In progress: Wire Host".to_string(),
                created_at: now_ms - 10_000,
                updated_at: now_ms - 1_000,
                owner_session: "neon-fixer".to_string(),
                owner_name: "Neon Fixer".to_string(),
                worker_sessions: vec!["nf68-intentions-entity".to_string()],
                live_state: "working".to_string(),
            },
        );
        live_goals.insert(
            "plan-unlinked".to_string(),
            LiveGoalInfo {
                plan_id: "plan-unlinked".to_string(),
                title: "Unlinked live goal".to_string(),
                status: "active".to_string(),
                completed_steps: 0,
                total_steps: 0,
                checkpoint: String::new(),
                created_at: now_ms - 5_000,
                updated_at: now_ms - 500,
                owner_session: "chopin".to_string(),
                owner_name: "Chopin".to_string(),
                worker_sessions: Vec::new(),
                live_state: "working".to_string(),
            },
        );

        let payload = assemble_payload(
            tracked,
            &HashMap::new(),
            &HashMap::new(),
            live_goals,
            now_ms,
        );

        // `items` contains ONLY tracked entities (4); unlinked live goal stays in `uncaptured_activity` (1).
        assert_eq!(payload.items.len(), 4);
        assert!(payload.items.iter().all(|i| i.source == "tracked"));
        assert_eq!(payload.uncaptured_activity.len(), 1);
        assert_eq!(payload.uncaptured_activity[0].source, "projected");
        assert_eq!(
            payload.uncaptured_activity[0].linked_plan_id,
            "plan-unlinked"
        );
        assert_eq!(payload.uncaptured_activity[0].progress, None);

        // Linked intention was enriched with real steps, checkpoint, and workers from `plan-1`.
        let Some(linked) = payload.items.iter().find(|i| i.id == "int-linked") else {
            panic!("expected int-linked in items");
        };
        assert_eq!(linked.completed_steps, 3);
        assert_eq!(linked.total_steps, 4);
        assert_eq!(linked.progress, Some(0.75));
        assert_eq!(linked.checkpoint, "In progress: Wire Host");
        assert_eq!(linked.worker_sessions, vec!["nf68-intentions-entity"]);

        // Captured / blocked / verify without steps have progress == None (serialized as JSON null).
        let Some(captured) = payload.items.iter().find(|i| i.id == "int-captured") else {
            panic!("expected int-captured in items");
        };
        assert_eq!(captured.progress, None);
        let serialized = json!(captured);
        assert_eq!(serialized.get("progress"), Some(&Value::Null));

        // Summary counts: attention = blocked + verify ONLY (never captured!), in_flight = triaged + active.
        assert_eq!(payload.summary.total, 4);
        assert_eq!(payload.summary.captured, 1);
        assert_eq!(payload.summary.triaged, 0);
        assert_eq!(payload.summary.active, 1);
        assert_eq!(payload.summary.verify, 1);
        assert_eq!(payload.summary.blocked, 1);
        assert_eq!(payload.summary.done, 0);
        assert_eq!(payload.summary.closed, 0);
        assert_eq!(payload.summary.in_flight, 1);
        assert_eq!(payload.summary.attention, 2);
        assert_eq!(payload.summary.uncaptured_count, 1);
    }

    #[test]
    fn merges_fragment_intentions_into_target_and_closes_source() {
        let now_ms = 1_764_930_900_000_i64;
        let mut records = vec![
            TrackedIntentionRecord {
                id: "int-target".to_string(),
                title: "Build intentions backend".to_string(),
                status: "active".to_string(),
                source_prompts: vec!["Build intentions backend".to_string()],
                prompt_entries: vec![PromptEntry {
                    id: "pe-1".to_string(),
                    text: "Build intentions backend".to_string(),
                    session: "neon-fixer".to_string(),
                    timestamp_ms: now_ms - 50_000,
                    message_id: "m-1".to_string(),
                }],
                status_history: vec![StatusHistoryEntry {
                    status: "active".to_string(),
                    at_ms: now_ms - 50_000,
                    actor: "host-ingress".to_string(),
                    note: String::new(),
                }],
                owner_session: "neon-fixer".to_string(),
                worker_sessions: vec!["nf68".to_string()],
                evidence: vec![IntentionEvidence {
                    kind: "commit".to_string(),
                    label: "1111111".to_string(),
                    target: "c1".to_string(),
                }],
                created_at: now_ms - 50_000,
                updated_at: now_ms - 40_000,
                ..TrackedIntentionRecord::default()
            },
            TrackedIntentionRecord {
                id: "int-fragment".to_string(),
                title: "Also add merge endpoint".to_string(),
                status: "captured".to_string(),
                source_prompts: vec!["Also add merge endpoint".to_string()],
                prompt_entries: vec![PromptEntry {
                    id: "pe-2".to_string(),
                    text: "Also add merge endpoint".to_string(),
                    session: "neon-fixer".to_string(),
                    timestamp_ms: now_ms - 10_000,
                    message_id: "m-2".to_string(),
                }],
                status_history: vec![StatusHistoryEntry {
                    status: "captured".to_string(),
                    at_ms: now_ms - 10_000,
                    actor: "host-ingress".to_string(),
                    note: String::new(),
                }],
                owner_session: "neon-fixer".to_string(),
                worker_sessions: vec!["nf69".to_string()],
                evidence: vec![IntentionEvidence {
                    kind: "pr".to_string(),
                    label: "#1032".to_string(),
                    target: "p1".to_string(),
                }],
                linked_plan_id: "plan-99".to_string(),
                created_at: now_ms - 10_000,
                updated_at: now_ms - 10_000,
                ..TrackedIntentionRecord::default()
            },
        ];

        // Self-merge is rejected.
        let self_merge = MergeIntentionsRequest {
            source_id: "int-target".to_string(),
            target_id: "int-target".to_string(),
            actor: Some("agent:neon-fixer".to_string()),
            note: None,
        };
        assert!(apply_merge_records(&mut records, &self_merge, now_ms).is_err());

        // Merging fragment into target consolidates prompts, evidence, workers, plan, and closes source.
        let merge_req = MergeIntentionsRequest {
            source_id: "int-fragment".to_string(),
            target_id: "int-target".to_string(),
            actor: Some("agent:neon-fixer".to_string()),
            note: None,
        };
        let Ok(merged_id) = apply_merge_records(&mut records, &merge_req, now_ms) else {
            panic!("merge should succeed");
        };
        assert_eq!(merged_id, "int-target");
        assert_eq!(records[0].prompt_entries.len(), 2);
        assert_eq!(records[0].source_prompts.len(), 2);
        assert_eq!(records[0].evidence.len(), 2);
        assert_eq!(records[0].worker_sessions, vec!["nf68", "nf69"]);
        assert_eq!(records[0].linked_plan_id, "plan-99");
        assert_eq!(records[0].status_history.len(), 2);
        assert_eq!(records[1].status, "closed");
        assert_eq!(records[1].superseded_by.as_deref(), Some("int-target"));
        assert_eq!(records[1].status_history.len(), 2);
    }

    #[test]
    fn promotes_uncaptured_live_goal_into_tracked_intention_idempotently() {
        let now_ms = 1_764_931_000_000_i64;
        let mut records = Vec::new();
        let live_goal = LiveGoalInfo {
            plan_id: "plan-77".to_string(),
            title: "Ship NF-68 Host changes".to_string(),
            status: "active".to_string(),
            completed_steps: 1,
            total_steps: 3,
            checkpoint: "In progress: Unit tests".to_string(),
            created_at: now_ms - 20_000,
            updated_at: now_ms - 5_000,
            owner_session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            worker_sessions: vec!["nf68-intentions-entity".to_string()],
            live_state: "working".to_string(),
        };
        let req = PromoteIntentionRequest {
            projected_id: "goal:plan-77".to_string(),
            source_prompt: Some("Track the NF-68 Host work".to_string()),
            actor: Some("owner".to_string()),
            ..PromoteIntentionRequest::default()
        };
        let Ok(promoted_id) = apply_promote_record(&mut records, &req, Some(&live_goal), now_ms)
        else {
            panic!("promote should succeed");
        };
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, promoted_id);
        assert_eq!(records[0].title, "Ship NF-68 Host changes");
        assert_eq!(records[0].status, "active");
        assert_eq!(records[0].linked_plan_id, "plan-77");
        assert_eq!(records[0].completed_steps, 1);
        assert_eq!(records[0].total_steps, 3);
        assert_eq!(records[0].progress, None);
        assert!(records[0].evidence.is_empty());
        assert_eq!(records[0].prompt_entries.len(), 1);

        // Promoting the same plan again is idempotent and returns the same intention ID.
        let Ok(second_id) =
            apply_promote_record(&mut records, &req, Some(&live_goal), now_ms + 100)
        else {
            panic!("idempotent promote should succeed");
        };
        assert_eq!(second_id, promoted_id);
        assert_eq!(records.len(), 1);

        // After promotion, assembling payload moves plan-77 out of uncaptured_activity into items.
        let mut live_map = BTreeMap::new();
        live_map.insert("plan-77".to_string(), live_goal);
        let payload = assemble_payload(records, &HashMap::new(), &HashMap::new(), live_map, now_ms);
        assert_eq!(payload.items.len(), 1);
        assert_eq!(payload.items[0].source, "tracked");
        assert!(payload.uncaptured_activity.is_empty());
        assert_eq!(payload.summary.uncaptured_count, 0);
    }

    #[test]
    fn does_not_silently_auto_seed_from_issue_register_file() {
        let dir = TestDir::new("no-autoseed");
        let seed_path = dir.path().join("issue_register.json");
        if let Err(err) = std::fs::write(
            &seed_path,
            br#"[{"id":"NF-99","title":"Phantom seed","status":"OPEN"}]"#,
        ) {
            panic!("failed writing seed fixture: {err}");
        }
        let loaded = load_tracked_records(dir.path(), 1_764_930_000_000);
        assert!(
            loaded.is_empty(),
            "fresh Host must not auto-seed phantom items from issue_register.json"
        );
    }

    #[test]
    fn persists_ingress_capture_atomically_to_items_json() {
        let dir = TestDir::new("ingress-disk");
        let t0 = 1_764_932_000_000_i64;
        let first = IngressCapture {
            text: "Fix Terminal crash on launch".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-disk-1".to_string(),
            timestamp_ms: t0,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let Ok(CaptureOutcome::Created(id)) = capture_from_ingress_at(dir.path(), &first) else {
            panic!("disk ingress capture should create intention");
        };
        let followup = IngressCapture {
            text: "Capture crash log and add regression test".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-disk-2".to_string(),
            timestamp_ms: t0 + 30_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let Ok(CaptureOutcome::Appended(appended_id)) =
            capture_from_ingress_at(dir.path(), &followup)
        else {
            panic!("disk ingress follow-up should append to captured intention");
        };
        assert_eq!(appended_id, id);

        let reloaded = load_tracked_records(dir.path(), t0 + 60_000);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].id, id);
        assert_eq!(reloaded[0].prompt_entries.len(), 2);
        assert_eq!(reloaded[0].status, "captured");
        assert_eq!(reloaded[0].progress, None);
    }

    #[test]
    fn imports_issue_register_seed_format_with_evidence_explicitly() {
        let raw = br#"[
            {
                "id": "NF-65",
                "title": "Custom dashboards as a menu item",
                "status": "OPEN",
                "prompts": ["P142"],
                "evidence_or_next_action": "Shipped Host Maxteabag/clarp#1028 and iOS branch feat/intentions-tab.",
                "owner": "Neon Fixer (lead; delegate to Neon-high helper)"
            },
            {
                "id": "NF-66",
                "title": "Intentions menu item",
                "status": "ACTIVE",
                "prompts": ["P143"],
                "evidence_or_next_action": "Build unified Intentions tab fed by Host goals.",
                "owner": "Neon Fixer"
            }
        ]"#;
        let Ok(parsed) = parse_import_payload(raw, 1_760_000_000_000) else {
            panic!("seed import should parse");
        };
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "NF-65");
        assert_eq!(parsed[0].status, "captured");
        assert_eq!(parsed[0].progress, None);
        assert_eq!(parsed[0].owner_session, "neon-fixer");
        assert_eq!(parsed[0].owner_name, "Neon Fixer");
        assert_eq!(parsed[0].source_prompts, vec!["P142"]);
        assert_eq!(parsed[0].prompt_entries.len(), 1);
        assert!(
            parsed[0]
                .evidence
                .iter()
                .any(|e| e.kind == "pr" && e.target.contains("Maxteabag/clarp/pull/1028"))
        );
        assert!(
            parsed[0]
                .evidence
                .iter()
                .any(|e| e.kind == "branch" && e.label == "feat/intentions-tab")
        );
        assert_eq!(parsed[1].status, "active");
        assert_eq!(parsed[1].progress, None);
    }

    #[test]
    fn extracts_goal_checkpoint_and_step_counts() {
        let plan = json!({
            "items": [
                { "title": "Audit menu", "status": "completed", "subtasks": [] },
                { "title": "Build Intentions API", "status": "in_progress", "subtasks": [
                    { "title": "Host route", "status": "completed" },
                    { "title": "iOS view", "status": "pending" }
                ]}
            ]
        });
        let (done, total, checkpoint) = extract_goal_checkpoint(&plan);
        assert_eq!(done, 2);
        assert_eq!(total, 4);
        assert_eq!(checkpoint, "In progress: Build Intentions API");
    }

    #[test]
    fn rejects_all_observed_false_positives_and_casual_qa_discussion() {
        let mut records = Vec::new();
        let t0 = 1_764_940_000_000_i64;

        // Real false positives observed live (Peter screenshot + 6 Chopin Q&A messages).
        let live_false_positives = [
            "huh",
            "both",
            "So but open code only get like the JSON file only has the ID. So does the JSON file contain the whole history or just a pointer?",
            "So what do you mean that a what do you mean that context for? Are you saying that a tool loads it lazily?",
            "Can u tell me about how Claude code vs opencode handles skills? Does opencode use markdown files too?",
            "On the Excel MCP thing, I don't think you are correct. I don't think a skill asks a model to run a separate daemon.",
            "Okay, so for the GitHub MCP is more useful. If the host has no shell or locally installed gh CLI it makes sense.",
            "the client launches the server? Really? But the server sometimes live on another host.",
        ];
        for (idx, text) in live_false_positives.iter().enumerate() {
            let capture = IngressCapture {
                text: (*text).to_string(),
                session: "chopin".to_string(),
                owner_name: "Chopin".to_string(),
                message_id: format!("fp-live-{idx}"),
                timestamp_ms: t0 + (idx as i64) * 5_000,
                is_human_user: true,
                last_agent_message_was_question: false,
            };
            let outcome = capture_into_records(&mut records, &capture);
            assert!(
                matches!(
                    outcome,
                    CaptureOutcome::SkippedTrivial | CaptureOutcome::SkippedNonActionable
                ),
                "live false positive MUST be rejected: '{text}' (got {outcome:?})"
            );
        }
        assert!(records.is_empty());

        // Reactions, choices, continuations, status checks, and conceptual questions.
        let other_false_positives = [
            "either",
            "all of them",
            "yes do both",
            "option 1",
            "option 2",
            "first one",
            "go ahead",
            "proceed",
            "continue",
            "try again",
            "looks good",
            "nice",
            "what?",
            "why?",
            "wait",
            "nevermind",
            "stop",
            "hæ",
            "begge",
            "kjør på",
            "greit",
            "fint",
            "status?",
            "any update?",
            "did that work?",
            "did it work?",
            "is it live yet?",
            "how is it going?",
            "How does X work?",
            "What is the difference between A and B?",
            "Explain why Tailscale uses DERP relays",
            "How does Clarp build the iOS app?",
            "Can you explain how to configure Tailscale?",
            "Build is green",
            "Fix looks good",
            "Update worked",
            "/home/user/.local/share/clarp-host/data/uploads/neon-fixer/u-0c7671a7922abb2b0e80d73f-clipboard.jpg",
        ];
        for (idx, text) in other_false_positives.iter().enumerate() {
            let capture = IngressCapture {
                text: (*text).to_string(),
                session: "neon-fixer".to_string(),
                owner_name: "Neon Fixer".to_string(),
                message_id: format!("fp-other-{idx}"),
                timestamp_ms: t0 + 100_000 + (idx as i64) * 1_000,
                is_human_user: true,
                last_agent_message_was_question: false,
            };
            let outcome = capture_into_records(&mut records, &capture);
            assert!(
                matches!(
                    outcome,
                    CaptureOutcome::SkippedTrivial | CaptureOutcome::SkippedNonActionable
                ),
                "expected non-intention to be rejected: '{text}' (got {outcome:?})"
            );
        }
        assert!(records.is_empty());
    }

    #[test]
    fn captures_genuine_actionable_intentions_and_strips_upload_paths_from_titles() {
        let t0 = 1_764_941_000_000_i64;

        // 1. Upload path stripped cleanly from title while raw text stays preserved in prompt_entries.
        let mut records = Vec::new();
        let with_upload = "We need to raise the standard of what we recognize as an intention \
            /home/user/.local/share/clarp-host/data/uploads/neon-fixer/u-0c7671a7922abb2b0e80d73f-clipboard-AB388D88-FF56-43AC-A88D-03083AD4C459.jpg";
        let capture = IngressCapture {
            text: with_upload.to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "msg-upload-1".to_string(),
            timestamp_ms: t0,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let CaptureOutcome::Created(_) = capture_into_records(&mut records, &capture) else {
            panic!("expected prompt with screenshot upload to be captured");
        };
        assert_eq!(
            records[0].title,
            "We need to raise the standard of what we recognize as an intention"
        );
        assert_eq!(records[0].prompt_entries[0].text, with_upload);

        // Source-code paths are preserved while /tmp and upload paths are stripped.
        assert_eq!(
            strip_attachment_paths(
                "Fix the parser in /home/user/GIT/clarp/server-rs/src/edge.rs /tmp/shot.png"
            ),
            "Fix the parser in /home/user/GIT/clarp/server-rs/src/edge.rs"
        );

        // 2. All positive actionable intention classes (English + Norwegian) MUST be captured.
        let positive_prompts = [
            "Fix the terminal crash when opening from More menu",
            "I want you to work on the WhatsApp stories for the updates, because clicking right does nothing",
            "I think it would be interesting to have a custom menu item where you can have the server serve your custom dashboards",
            "Always update workstation-a Host when you want",
            "Research AI vendor GDPR DPAs and produce a PDF report",
            "Add an obvious back/close button to Quick Chat",
            "Raise the bar for intention detection",
            "Can you fix the login timeout on iOS?",
            "Stop notifying me about failed turns",
            "The terminal crashes every time I tap More",
            "Fiks terminal-krasjen",
            "Vi må forbedre hvordan intensjoner gjenkjennes",
            "Lag en ny side for egendefinerte dashboards",
            "Bygg støtte for sletting av intensjoner",
            "Oppdater workstation-a Host til siste versjon",
            "Kan du legge til en knapp for å slette intensjoner?",
        ];
        for (idx, text) in positive_prompts.iter().enumerate() {
            let mut single = Vec::new();
            let input = IngressCapture {
                text: (*text).to_string(),
                session: "neon-fixer".to_string(),
                owner_name: "Neon Fixer".to_string(),
                message_id: format!("pos-{idx}"),
                timestamp_ms: t0 + (idx as i64) * 1_000,
                is_human_user: true,
                last_agent_message_was_question: false,
            };
            let outcome = capture_into_records(&mut single, &input);
            assert!(
                matches!(outcome, CaptureOutcome::Created(_)),
                "genuine actionable intention MUST be captured: '{text}' (got {outcome:?})"
            );
            assert_eq!(single.len(), 1);
        }
    }

    #[test]
    fn fragment_grouping_never_attaches_trivial_or_conversational_replies() {
        let mut records = Vec::new();
        let t0 = 1_764_942_000_000_i64;

        let initial = IngressCapture {
            text: "Raise the bar for intention detection".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "frag-1".to_string(),
            timestamp_ms: t0,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let CaptureOutcome::Created(id) = capture_into_records(&mut records, &initial) else {
            panic!("initial actionable prompt should create intention");
        };

        // Trivial, reaction, choice, status, and Q&A follow-ups within 3 minutes MUST NOT attach.
        for noise in [
            "huh",
            "both",
            "yes do both",
            "did that work?",
            "Can u tell me how opencode handles skills?",
            "/home/user/.local/share/clarp-host/data/uploads/neon-fixer/u-only-image.png",
        ] {
            let msg = IngressCapture {
                text: noise.to_string(),
                session: "neon-fixer".to_string(),
                owner_name: "Neon Fixer".to_string(),
                message_id: format!("frag-noise-{noise}"),
                timestamp_ms: t0 + 10_000,
                is_human_user: true,
                last_agent_message_was_question: false,
            };
            let outcome = capture_into_records(&mut records, &msg);
            assert!(
                matches!(
                    outcome,
                    CaptureOutcome::SkippedTrivial | CaptureOutcome::SkippedNonActionable
                ),
                "noise '{noise}' must not attach to captured intention (got {outcome:?})"
            );
        }
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].prompt_entries.len(), 1);
        assert_eq!(records[0].source_prompts.len(), 1);

        // Substantive actionable follow-up within 3 minutes DOES attach.
        let substantive = IngressCapture {
            text: "Also strip upload file paths before generating the title".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "frag-real-2".to_string(),
            timestamp_ms: t0 + 20_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        assert_eq!(
            capture_into_records(&mut records, &substantive),
            CaptureOutcome::Appended(id)
        );
        assert_eq!(records[0].prompt_entries.len(), 2);
    }

    #[test]
    fn context_aware_reply_guard_rejects_short_answers_to_agent_questions() {
        assert!(agent_message_asks_question(
            "Should I use SQLite or keep the JSON store?"
        ));
        assert!(agent_message_asks_question(
            "Which approach do you prefer?\n1. Option A\n2. Option B"
        ));
        assert!(agent_message_asks_question(
            "Let me know which option you prefer before I proceed."
        ));
        assert!(!agent_message_asks_question(
            "Shipped the fix and pushed commit abc1234."
        ));

        let mut records = Vec::new();
        let t0 = 1_764_943_000_000_i64;

        // Short replies answering an agent's question MUST be rejected.
        for reply in [
            "Use SQLite for now",
            "Keep the JSON file",
            "Yes include unit tests",
            "The dark blue theme",
            "Bruk SQLite i stedet",
        ] {
            let input = IngressCapture {
                text: reply.to_string(),
                session: "neon-fixer".to_string(),
                owner_name: "Neon Fixer".to_string(),
                message_id: format!("q-reply-{reply}"),
                timestamp_ms: t0,
                is_human_user: true,
                last_agent_message_was_question: true,
            };
            assert_eq!(
                capture_into_records(&mut records, &input),
                CaptureOutcome::SkippedNonActionable,
                "short answer '{reply}' to agent question should be skipped"
            );
        }
        assert!(records.is_empty());

        // A clear, standalone new directive is STILL captured even when the agent ended with a question.
        let fresh = IngressCapture {
            text: "Add an obvious back/close button to Quick Chat".to_string(),
            session: "neon-fixer".to_string(),
            owner_name: "Neon Fixer".to_string(),
            message_id: "q-fresh-1".to_string(),
            timestamp_ms: t0 + 1_000,
            is_human_user: true,
            last_agent_message_was_question: true,
        };
        assert!(matches!(
            capture_into_records(&mut records, &fresh),
            CaptureOutcome::Created(_)
        ));
    }

    #[test]
    fn delete_record_removes_tracked_intention_cleanly() {
        let mut records = vec![
            TrackedIntentionRecord {
                id: "int-keep11".to_string(),
                title: "Keep me".to_string(),
                status: "captured".to_string(),
                ..TrackedIntentionRecord::default()
            },
            TrackedIntentionRecord {
                id: "int-f4efb93b52a2".to_string(),
                title: "huh".to_string(),
                status: "captured".to_string(),
                ..TrackedIntentionRecord::default()
            },
        ];

        let Ok(removed) = delete_record(&mut records, "INT-F4EFB93B52A2") else {
            panic!("expected case-insensitive delete to succeed");
        };
        assert_eq!(removed, "int-f4efb93b52a2");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "int-keep11");

        let Err(missing) = delete_record(&mut records, "int-f4efb93b52a2") else {
            panic!("deleting already-removed intention should return NOT_FOUND");
        };
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let Err(invalid) = delete_record(&mut records, "../bad") else {
            panic!("invalid id should return BAD_REQUEST");
        };
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn rejects_socratic_explanatory_study_replies_while_keeping_real_directives() {
        let socratic_false_positives = [
            "so the practical consequence would be that if i want to find the people who are not coming, their names arent ranked first",
            "well you have to multiply the vector score by an appropriate amount to balance out the BM25 standard.",
            "well, you need to calculate the delta, the least difference between all axis. so you need to calculate citys A X, with city B X, and also Y vs city B y, and then do that 1024 times, and then do that 500 million times",
            "right, so thats why we need to put the header in there.",
            "aha! because we need to be able to associate the content of the same context due to overlap, but we cant guarantee due to arbitrary length that other tickets wont end up on other tickets. so we are using the header to... idk... tell it that its a different context... and then programmatically discard due to like a special YAML format or something?",
            "hmm... so you embed the users questions with QWEN... so it translates his words into vectors, and it has to be compared to auto tasks that was embedded into vectors.. and we need to figure out if they match. i would be really surprised if there would be a match. i think the search would fail.",
            "so basically when you query the index, you need to normalize both scores first.",
        ];
        for text in socratic_false_positives {
            assert!(
                !qualifies_as_intention(text, true),
                "Socratic reply (after question) MUST be rejected: '{text}'"
            );
            assert!(
                !qualifies_as_intention(text, false),
                "Socratic explanatory prose MUST be rejected: '{text}'"
            );
        }

        let real_directives = [
            "i will answer the question. but i just want you to remember till later that im curious why we use different embedding models across our projects. lets come back to that later tho",
            "IssueTracker: Wrong. Check the repo in Github for Acme Corp. Soren has been responsible for this.",
            "i think each word gets their own embedding? maybe we can have a sub agent do research while you are socrates. Btw: Rename yourself to socrates with appropriate profile pic.",
            "ask Aquarius about the FINN annonse of our position. Generate 10 interview questions for the role",
            "Can we allow up to 6 menu items visible in the bar??",
        ];
        for text in real_directives {
            assert!(
                qualifies_as_intention(text, true),
                "real directive (after question) MUST still qualify: '{text}'"
            );
            assert!(
                qualifies_as_intention(text, false),
                "real directive MUST qualify: '{text}'"
            );
        }
    }

    #[test]
    fn capture_batch_skips_disk_io_when_no_messages_qualify_and_captures_when_actionable() {
        let dir = TestDir::new("batch-prefilter");
        let items_path = dir.path().join(ITEMS_FILE);

        // Trivial & non-actionable prompts must not even create items.json on disk.
        capture_batch_at(
            dir.path(),
            &[
                IngressCapture {
                    text: "ok thanks".to_string(),
                    session: "alpha".to_string(),
                    owner_name: "Alpha".to_string(),
                    message_id: "m-1".to_string(),
                    timestamp_ms: 1_700_000_000_000,
                    is_human_user: true,
                    last_agent_message_was_question: false,
                },
                IngressCapture {
                    text: "well you have to multiply the vector score by an appropriate amount to balance out the BM25 standard.".to_string(),
                    session: "alpha".to_string(),
                    owner_name: "Alpha".to_string(),
                    message_id: "m-2".to_string(),
                    timestamp_ms: 1_700_000_001_000,
                    is_human_user: true,
                    last_agent_message_was_question: false,
                },
            ],
        );
        assert!(
            !items_path.exists(),
            "non-actionable batch must write no items.json"
        );

        // Actionable prompt writes items.json once and deduplicates on repeat.
        let actionable = IngressCapture {
            text: "Fix the terminal crash when opening from More menu".to_string(),
            session: "alpha".to_string(),
            owner_name: "Alpha".to_string(),
            message_id: "m-3".to_string(),
            timestamp_ms: 1_700_000_002_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        capture_batch_at(dir.path(), &[actionable.clone()]);
        assert!(
            items_path.exists(),
            "actionable batch should write items.json"
        );
        let loaded = load_tracked_records(dir.path(), 1_700_000_003_000);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].status, "captured");
        assert_eq!(loaded[0].status_history[0].actor, "intentions-observer");

        capture_batch_at(dir.path(), &[actionable]);
        let after_dup = load_tracked_records(dir.path(), 1_700_000_004_000);
        assert_eq!(after_dup.len(), 1);
        assert_eq!(after_dup[0].prompt_entries.len(), 1);
    }

    #[test]
    fn seen_message_ids_dedups_and_evicts_oldest_beyond_cap() {
        let mut seen = SeenMessageIds::default();
        assert!(seen.insert("k-0".to_string()));
        assert!(!seen.insert("k-0".to_string()));
        for i in 1..=OBSERVER_SEEN_MAX {
            assert!(seen.insert(format!("k-{i}")));
        }
        assert_eq!(seen.set.len(), OBSERVER_SEEN_MAX);
        assert!(
            seen.insert("k-0".to_string()),
            "oldest entry should have been evicted once cap exceeded"
        );
    }
}
