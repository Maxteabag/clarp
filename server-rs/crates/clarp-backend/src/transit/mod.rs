//! Carrying a conversation into another tool: what an agent that changes its backend keeps.
//!
//! An agent that moves from one tool to another keeps its conversation. The Host has its own
//! record of what was said (the user's words and the agent's answers, turn by turn), and a
//! writer here puts that record where the target tool keeps its sessions, in the tool's own
//! format, so that the tool's next turn continues it as one of its own. What is carried is
//! the text of each turn, in order, with the tools the agent used and what they gave back:
//! in the target's own form where it has one (Claude's `tool_use` and `tool_result` blocks,
//! Codex's `function_call` and `function_call_output` items, Muse's committed call and
//! result records, OpenCode's tool parts), and as
//! quoted blocks in the text where it has none (Grok, and the record Antigravity and OpenCode
//! are given at the head of a new session, [`quoted`]). A result longer than [`RESULT_MOST`]
//! is cut, with a line that says how much was. Attachments are carried as what the user's
//! message holds of them, the path of each file, never their content. Thinking is left out on
//! purpose: it holds for the model that thought it (Claude signs its own), not another.
//!
//! This is the `transit` tool's injectors, rebuilt for the Host (its notes on the formats are
//! the rules: a Claude assistant row has a list of blocks as its content, never a string; a
//! Codex rollout begins with `session_meta` and carries the text in `response_item` messages;
//! a Grok summary names a model; OpenCode is handed its session through its own import).
//! Antigravity has no writer: its database is never opened while it may run.
//!
//! A writer writes and registers, and nothing else: it never runs the tool. What it wrote is
//! named in [`Written`], so that whoever asked can take it back ([`Written::undo`]) when the
//! change it was for does not happen. A writer that fails takes back what it wrote itself.


mod budget;
mod claude;
mod codex;
mod grok;
mod muse;
mod opencode;
mod results;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub use budget::{
    CARRIED_MOST, Fitted, SUMMARY_ASK, SUMMARY_MOST, Summary, SummaryBy, budget, budget_of_tokens,
    context_tokens, fitted, summary_reading, summary_turn, with_head,
};
pub use claude::ClaudeWriter;
pub use codex::CodexWriter;
pub use grok::{GrokWriter, url_encoded};
pub use muse::MuseWriter;
pub use opencode::{OpenCodeWriter, opencode_id};
pub use results::{CALL_ID_MOST, RESULT_MOST, Used, cut, quoted, whole_results, with_quoted};

/// Who said it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One thing that was said in the conversation, as the Host recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub role: Role,
    pub text: String,
    pub at_ms: i64,
    /// The tools an answer used after its text, in order: none for a user's message.
    pub tools: Vec<Used>,
}

impl Said {
    /// A thing said, without tools.
    pub fn new(role: Role, text: impl Into<String>, at_ms: i64) -> Self {
        Self {
            role,
            text: text.into(),
            at_ms,
            tools: Vec::new(),
        }
    }

    /// How many signs it takes of what is carried: its text, and of each tool what is
    /// carried of its input and result.
    pub fn size(&self) -> usize {
        self.text.chars().count()
            + self
                .tools
                .iter()
                .map(|used| used.name.len() + used.input_text().len() + used.result().len())
                .sum::<usize>()
    }

    fn carried(&self) -> bool {
        !self.text.trim().is_empty() || !self.tools.is_empty()
    }
}

/// Where a writer writes, and what it says of the session.
#[derive(Debug, Clone)]
pub struct Place {
    /// The target tool's own directory: Claude Code's configuration directory, Codex's home,
    /// the folder of an OpenCode agent's own database (`opencode_store::home`).
    /// [`tool_home`] says where the Host's turns find it.
    pub tool_home: PathBuf,
    /// The directory the agent works in: the tool files its sessions by it.
    pub cwd: String,
    pub now_ms: i64,
    /// The version of the tool, as it says it (`2.1.321`), when the Host knows it.
    pub tool_version: Option<String>,
    /// The model the agent runs on there, when one is chosen.
    pub model: Option<String>,
    /// The tool's program, for a tool a session is handed to (OpenCode's `import`).
    pub program: Option<PathBuf>,
}

/// What a writer did: the session it made, and what to remove to take it back.
#[derive(Debug)]
#[must_use = "a session that is not used is taken back with `undo`"]
pub struct Written {
    /// The tool's own name for the session: what its next turn resumes.
    pub session: String,
    /// How many things that were said it holds.
    pub carried: usize,
    files: Vec<PathBuf>,
    /// Directories it made for the session alone, removed once empty.
    dirs: Vec<PathBuf>,
    rows: Vec<(PathBuf, String)>,
}

impl Written {
    /// Removes what was written, as far as it can. Nothing of it is ever named to the tool.
    pub fn undo(self) {
        for (index, id) in &self.rows {
            if let Ok(db) = rusqlite::Connection::open(index) {
                let _ = db.busy_timeout(std::time::Duration::from_secs(5));
                let _ = db.execute("DELETE FROM threads WHERE id = ?1", [id]);
            }
        }
        for file in self.files.iter().rev() {
            let _ = std::fs::remove_file(file);
        }
        for dir in self.dirs.iter().rev() {
            let _ = std::fs::remove_dir(dir);
        }
    }

    /// The files it wrote, for a test or a log line.
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }
}

/// How a writer failed: in making the session, or in telling the tool of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    Translate(String),
    Register(String),
}

impl Failed {
    /// The stage a client is told.
    pub fn stage(&self) -> &'static str {
        match self {
            Failed::Translate(_) => "translate",
            Failed::Register(_) => "register",
        }
    }

    pub fn why(&self) -> &str {
        match self {
            Failed::Translate(why) | Failed::Register(why) => why,
        }
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.stage(), self.why())
    }
}

/// One target tool.
pub trait Writer: Send + Sync {
    fn backend(&self) -> &'static str;
    /// Writes `said` as a session of the tool and registers it where the tool looks for it.
    fn write(&self, said: &[Said], place: &Place) -> Result<Written, Failed>;
    /// Validates a prepared session before the Host activates it (issue #938).
    fn validate(&self, _written: &Written) -> Result<(), Failed> {
        Ok(())
    }
}

/// Validates a prepared destination session for `backend` before activating it.
pub fn validate(backend: &str, written: &Written) -> Result<(), Failed> {
    match writer(backend) {
        Some(writer) => writer.validate(written),
        None => Ok(()),
    }
}

/// The writer of a tool, for a tool a conversation can be written into natively.
///
/// OpenCode has none for now: a session handed to its import is taken, but OpenCode's own
/// free models then refuse every turn on it ("Free usage limit reached") while they answer a
/// session OpenCode began itself (issue 720, measured with 1.18.33). Its next turn begins a
/// session of its own with the Host's record at its head, as Antigravity's does.
/// [`OpenCodeWriter`] stays, tested against a genuine export, for when that is understood.
pub fn writer(backend: &str) -> Option<&'static dyn Writer> {
    match backend {
        "claude" => Some(&ClaudeWriter),
        "codex" => Some(&CodexWriter),
        "grok" => Some(&GrokWriter),
        "muse" => Some(&MuseWriter),
        _ => None,
    }
}

/// Where the Host's turns find a tool's own directory, for a user whose home is `home`: as the
/// tool itself reads it, from the environment the turns inherit.
pub fn tool_home(backend: &str, home: &Path) -> PathBuf {
    let from = |name: &str, fallback: &str| {
        std::env::var_os(name)
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home.join(fallback), PathBuf::from)
    };
    match backend {
        "claude" => from("CLAUDE_CONFIG_DIR", ".claude"),
        "codex" => from("CODEX_HOME", ".codex"),
        "grok" => crate::past::native_home(clarp_kernel::grok_muse::Tool::Grok, home),
        "muse" => crate::past::native_home(clarp_kernel::grok_muse::Tool::Muse, home),
        _ => home.to_path_buf(),
    }
}

/// From which thing that was said on the conversation is carried: the newest that fit in
/// `most` signs together, and never one cut in half.
pub fn kept_from(said: &[Said], most: usize) -> usize {
    let mut size = 0usize;
    for (at, one) in said.iter().enumerate().rev() {
        size += one.size();
        if size > most {
            return at + 1;
        }
    }
    0
}

// ---- ids and moments ------------------------------------------------------------------------

fn random(count: usize) -> Result<Vec<u8>, Failed> {
    let mut bytes = vec![0u8; count];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|why| Failed::Translate(format!("no random bytes: {why}")))?;
    Ok(bytes)
}

fn hyphenated(bytes: &[u8]) -> String {
    let h: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// A random UUID of version 4, as Claude Code names its sessions.
pub fn uuid4() -> Result<String, Failed> {
    let mut bytes = random(16)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(hyphenated(&bytes))
}

/// A UUID of version 7, ordered by time, as Codex and Grok name theirs.
pub fn uuid7(now_ms: i64) -> Result<String, Failed> {
    let mut bytes = random(16)?;
    let ms = u64::try_from(now_ms.max(0)).unwrap_or(0).to_be_bytes();
    bytes[..6].copy_from_slice(&ms[2..]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(hyphenated(&bytes))
}

fn stamp(ms: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

/// A moment as the tools write it: `2026-11-22T20:15:07.123Z`.
fn iso(ms: i64) -> String {
    let at = stamp(ms);
    format!(
        "{}.{:03}Z",
        at.strftime("%Y-%m-%dT%H:%M:%S"),
        ms.rem_euclid(1000)
    )
}

/// The first line of what was first asked, as a title.
fn title(said: &[Said], most: usize) -> String {
    let first = said
        .iter()
        .find(|one| one.role == Role::User && !one.text.trim().is_empty())
        .map_or("Continued conversation", |one| one.text.as_str());
    let joined = first.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(most).collect()
}

/// Writes a new file whole or not at all: under a name of its own beside it first, then put
/// in place. A file that is there already is never written over.
fn write_new(path: &Path, body: &[u8]) -> Result<(), Failed> {
    let fail = |why: std::io::Error| Failed::Translate(format!("{}: {why}", path.display()));
    let dir = path
        .parent()
        .ok_or_else(|| Failed::Translate(format!("{} has no directory", path.display())))?;
    std::fs::create_dir_all(dir).map_err(fail)?;
    if path.exists() {
        return Err(Failed::Translate(format!("{} exists", path.display())));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let aside = dir.join(format!(".{name}.carrying"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&aside)
        .map_err(fail)?;
    let written = file.write_all(body).and_then(|()| file.sync_all());
    drop(file);
    if let Err(why) = written.and_then(|()| std::fs::hard_link(&aside, path)) {
        let _ = std::fs::remove_file(&aside);
        return Err(fail(why));
    }
    let _ = std::fs::remove_file(&aside);
    Ok(())
}

fn lines(rows: &[Value]) -> Vec<u8> {
    let mut body = Vec::new();
    for row in rows {
        body.extend_from_slice(row.to_string().as_bytes());
        body.push(b'\n');
    }
    body
}

fn spoken(said: &[Said]) -> impl Iterator<Item = &Said> {
    said.iter().filter(|one| one.carried())
}
