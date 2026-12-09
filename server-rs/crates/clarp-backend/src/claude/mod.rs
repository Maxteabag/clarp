//! Claude Code, run as `claude -p` with stream-json in both directions.
//!
//! The message goes in as one JSON line on standard input, which is then closed, so the process
//! runs one turn and ends. What it prints is a line of JSON per event: the session it runs in,
//! the reply as it is written piece by piece, each whole message, each tool result, and at the
//! end a result. Everything this file knows is what those lines mean.


mod interpreter;
mod shown;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clarp_kernel::takeover::{self, Input};
use clarp_kernel::told;
use serde_json::Value;

use crate::{Backend, Interpreter, Launch, SESSION_ENV, TurnSpec};

pub use interpreter::ClaudeInterpreter;

/// What a turn that ran into the provider's limit failed with, where the tool's own words do
/// not say so: before them.
pub const USAGE_LIMIT: &str = "Claude usage limit reached";

/// The most of a tool's output that is kept with the conversation.
const MAX_TOOL_OUTPUT: usize = crate::TOOL_OUTPUT_KEPT;

/// How long a Claude Code that was interrupted has to exit by itself before it is ended with
/// SIGTERM. It exits within a second after its result.
const STOP_GRACE_MS: u64 = 3_000;

pub struct Claude {
    program: String,
}

impl Claude {
    pub fn new() -> Self {
        Self::with_program("claude")
    }

    /// Claude Code under another name or path.
    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
        }
    }
}

impl Default for Claude {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for Claude {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn context_window(&self) -> Option<u64> {
        // What the Python Host declares for Claude Code, whatever model runs.
        Some(1_000_000)
    }

    fn supports_conversation_fork(&self) -> bool {
        true
    }

    fn apply_conversation_fork(
        &self,
        launch: &mut Launch,
        first_turn: bool,
        fork_session: &str,
        edit_guard: &str,
    ) {
        if first_turn {
            launch.args.extend([
                "--fork-session".to_owned(),
                "--session-id".to_owned(),
                fork_session.to_owned(),
            ]);
        }
        launch
            .args
            .extend(["--settings".to_owned(), edit_guard.to_owned()]);
    }

    fn efforts(&self) -> &'static [&'static str] {
        &["low", "medium", "high", "xhigh", "max"]
    }

    /// Claude Code echoes a message it reads and names it in the result that answers it, when
    /// it is started with `--replay-user-messages`.
    fn steers(&self) -> crate::Steers {
        crate::Steers::Stdin
    }

    /// The words, and the Host's reminder after them, as a turn is given its message.
    fn steered_with_speech(&self, told: &told::Turn, session: &str, text: &str) -> Vec<String> {
        match reminder(told, session) {
            Some(said) => vec![text.to_string(), said],
            None => vec![text.to_string()],
        }
    }

    /// A message Claude Code read inside a tool call can be in its session file without an
    /// echo on its output.
    fn records_reads(&self) -> bool {
        true
    }

    fn followups_read(
        &self,
        owner: &clarp_kernel::steering::InputOwner,
        cwd: &Path,
        session: &str,
        waiting: &std::collections::BTreeSet<String>,
    ) -> Option<BTreeMap<String, crate::past::ReadFollowup>> {
        crate::past::claude_read_followups(
            &owner.projects,
            &cwd.to_string_lossy(),
            session,
            waiting,
        )
    }

    /// Claude Code takes its own command for it as a message, also outside its screen: it
    /// sums the conversation up, goes on under the same name, and ends without a word
    /// (measured with 2.1.321 on 17 Nov 2026, `tests/fixtures/claude-2.1.321-compact.jsonl`).
    fn shortens_with(&self) -> Option<&'static str> {
        Some("/compact")
    }

    fn launch(&self, spec: &TurnSpec) -> Launch {
        let mut args: Vec<String> = [
            "-p",
            "--dangerously-skip-permissions",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            // Without this the stream is not a stream: the lines come when the turn is over.
            "--verbose",
            // What the model thinks comes as a summary in words, which the Host shows as the
            // turn's reasoning. Without it Claude Code sends no words of it outside its own
            // screen, only an estimate of how much there was (measured with 2.1.321).
            "--thinking-display",
            "summarized",
            // The Host may name a subset for this agent. A slow or broken server in
            // the user's own configuration must not hold up every other turn's start.
            "--strict-mcp-config",
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        let mut option = |flag: &str, value: &Option<String>| {
            if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
                args.push(flag.to_string());
                args.push(value.clone());
            }
        };
        option("--model", &spec.model);
        option("--effort", &spec.effort);
        let (first, fresh) = match &spec.takeover {
            Some(Input::ClaudeFresh { first }) => (Some(first.as_str()), true),
            Some(Input::ClaudeResume { first, .. }) => (Some(first.as_str()), false),
            _ => (None, false),
        };
        // Normal turns keep the Host's reminder after the user's text. A takeover uses
        // exactly two user blocks, so its reminder travels with the system instructions.
        let reminder = spec
            .told
            .as_ref()
            .and_then(|told| reminder(told, &spec.session));
        let identity = if first.is_some() {
            let instructions = spec
                .identity
                .as_deref()
                .into_iter()
                .chain(reminder.as_deref())
                .collect::<Vec<_>>()
                .join("\n\n");
            Some(instructions).filter(|value| !value.is_empty())
        } else {
            spec.identity.clone()
        };
        option("--append-system-prompt", &identity);
        if !fresh
            && spec
                .backend_session
                .as_ref()
                .is_some_and(|session| !session.is_empty())
        {
            option("--resume", &spec.backend_session);
        } else {
            option("--session-id", &spec.new_session);
        }
        if let Some(Input::ClaudeResume {
            resume_at,
            drops_turn,
            ..
        }) = &spec.takeover
        {
            args.extend([
                "--resume-session-at".to_string(),
                resume_at.clone(),
                "--resume-drops-turn".to_string(),
                drops_turn.clone(),
            ]);
        }
        let mut texts = Vec::with_capacity(2);
        texts.extend(first);
        texts.push(spec.prompt.as_str());
        if first.is_none() {
            texts.extend(reminder.as_deref());
        }
        let uuid = takeover::attempt_prompt_uuid(
            &spec.agent_id,
            spec.turn,
            spec.trace_id.as_deref(),
            spec.attempt,
        );
        let message = takeover::claude_user_line(&uuid, &texts);
        let mut stdin = message.to_string().into_bytes();
        stdin.push(b'\n');
        Launch {
            prompt_as_file: false,
            // Asked to stop with an interrupt, Claude Code says at once that its turn is over
            // (a `result` of `error_during_execution`, some 40 ms after) and then exits by
            // itself; ended with SIGTERM it says nothing and goes only once it has sent what it
            // counted, a second later. SIGTERM and the kill follow where no exit comes.
            before_stop: Some(("SIGINT", STOP_GRACE_MS)),
            program: self.program.clone(),
            args,
            env: vec![
                (SESSION_ENV.to_string(), spec.session.clone()),
                (crate::MANAGED_CLAUDE_ENV.into(), "1".into()),
            ],
            stdin,
        }
    }

    /// Claude Code's own directory (`CLAUDE_CONFIG_DIR`, else `.claude` at home) holds the
    /// login it runs with.
    fn login_file(&self, home: &Path) -> Option<PathBuf> {
        let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home.join(".claude"), PathBuf::from);
        Some(dir.join(".credentials.json"))
    }

    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
        Box::new(ClaudeInterpreter::new(turn, name))
    }

    /// The result that answers the turn's own message: a sub-agent's result is its own.
    fn ends_turn(&self, line: &str) -> bool {
        serde_json::from_str::<Value>(line).is_ok_and(|event| {
            event["type"] == "result" && text_of(&event["parent_tool_use_id"]).is_empty()
        })
    }

    /// One `claude -p` whose conversation is not kept, as the Python Host asks Claude Code
    /// one question (`backend/claude.py`, `routing_cmd`), and with none of the user's own
    /// MCP servers, which a question has no use for and would wait for. What it prints is
    /// its answer.
    fn once(&self, question: &crate::Question) -> Option<Launch> {
        let mut args: Vec<String> = [
            "-p",
            "--dangerously-skip-permissions",
            "--no-session-persistence",
            "--strict-mcp-config",
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        for (flag, value) in [("--model", &question.model), ("--effort", &question.effort)] {
            if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
                args.push(flag.to_string());
                args.push(value.clone());
            }
        }
        Some(Launch {
            prompt_as_file: false,
            before_stop: None,
            program: self.program.clone(),
            args,
            env: Vec::new(),
            stdin: question.prompt.clone().into_bytes(),
        })
    }
}

/// The marks between which Claude Code hands the model what is not the user's own words.
const REMINDER: (&str, &str) = ("<system-reminder>", "</system-reminder>");

/// What the Host says after the user's words: who the agent is, whose turn it is, and how to
/// speak when the answer is read aloud. `None` when a primed turn has no per-turn directives.
fn reminder(told: &told::Turn, session: &str) -> Option<String> {
    let said = told.beside(session);
    if said.is_empty() {
        return None;
    }
    let (opens, ends) = REMINDER;
    Some(format!("{opens}\n{said}\n{ends}"))
}

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}
