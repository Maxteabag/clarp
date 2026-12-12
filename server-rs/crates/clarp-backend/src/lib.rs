//! Backends: the tools that do an agent's work.
//!
//! A backend is two things and nothing else. It knows how to start its tool for one turn
//! ([`Backend::launch`]), and it knows what the lines that tool prints mean ([`Interpreter`]).
//! It never runs anything and never touches the server: the shim runs the tool and records what
//! it prints, and an interpreter is a fold over that record. Given the same records it gives the
//! same signals, however they are cut into reads and however often the server restarted in
//! between. That is what lets a server that comes back in the middle of a turn read the turn's
//! spool from its beginning and arrive exactly where the one before it was.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clarp_kernel::conversation::{Notice, Reply, ToolCall};
use clarp_kernel::live::Glimpse;
use clarp_kernel::turn::{Activity, RunOutcome};
use clarp_spool::Record;

pub mod agy;
pub mod agy_acp;
pub mod catalogue;
pub mod claude;
pub mod codex;
pub mod gateway;
mod grok_muse;
pub mod history;
pub mod limits;
pub mod opencode;
pub mod opencode_store;
pub mod own_provider;
pub mod past;
pub mod scripted;
pub mod transit;

/// R111: this provider process belongs to a managed Rust Claude turn.
pub use clarp_child::MANAGED_CLAUDE_ENV;
/// The environment variable that tells a tool, its hooks and its skills which agent they work for.
/// The name is the Python Host's: every skill written for it reads this.
pub use clarp_child::SESSION_ENV;

/// How a running turn of a tool takes another message of the user's ([`Backend::steers`]).
/// A message it does not read runs as a turn of its own afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steers {
    /// It does not: the message waits for a turn of its own.
    No,
    /// On the turn's standard input, which the shim keeps open until the tool's first result.
    /// The tool says on its output when it read the message and which result answers it
    /// (`clarp_kernel::steering`): Claude Code, and the agy-acp driver.
    Stdin,
    /// As words for a turn of a lane (Codex, Muse, OpenCode), which says on its spool when it
    /// takes them and which it read. Only while the owner's setting runs chat turns on the lane.
    Words,
}

/// What a backend needs to know to start one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSpec {
    pub agent_id: String,
    /// The agent's session name: what its tools know it by.
    pub session: String,
    pub turn: u64,
    pub attempt: u32,
    /// The trace of the message this attempt answers.
    pub trace_id: Option<String>,
    pub takeover: Option<clarp_kernel::takeover::Input>,
    pub cwd: PathBuf,
    /// The message this turn answers.
    pub prompt: String,
    /// The tool's own session to continue, when the agent has one.
    pub backend_session: Option<String>,
    /// The name the Host wants the tool to give a session it starts. A tool that can be told
    /// uses it, so that the conversation has its name before the tool has said a word.
    pub new_session: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// What the agent is told about who it is, on top of the tool's own instructions.
    pub identity: Option<String>,
    /// What the Host tells the tool with this prompt: to use the Host's own tools, whose
    /// turn this is and, for an answer that is read aloud, how to speak. `None`: nothing.
    pub told: Option<clarp_kernel::told::Turn>,
}

/// One question to a tool's model, outside every conversation: answered once, and nothing
/// of it kept by the tool. What a janitor that answers one request asks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Question {
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Something a tool's model is to read and say something of, and must never act on: a
/// janitor that explains what agents do is shown what they did, which is whatever stood in
/// their work.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    /// How to answer: for whom, how long.
    pub instructions: String,
    /// What is to be read.
    pub asked: String,
    /// The shape the answer has to have, as a JSON schema.
    pub schema: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// How to start a tool for a [`Reading`]: in a directory of its own that holds these files
/// and nothing else, with nothing to act with, and with no more of the Host's environment
/// than is named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Apart {
    /// `{dir}` in an argument stands for the directory the tool is started in.
    pub launch: Launch,
    /// The files it is given there, each by its name.
    pub files: Vec<(String, String)>,
    /// The variables of the environment it is left with.
    pub keeps: Vec<&'static str>,
}

/// What a tool is given of its user's home when it answers one question in a home of its
/// own: a tool that keeps every conversation it ever had in its user's home, and lets go
/// of the oldest, would otherwise forget its agents' conversations for the questions a
/// Host asks it all day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnHome {
    /// What is linked there from the user's home, by its place in it: the tool's login, so
    /// that a login that is made anew reaches it.
    pub linked: &'static [&'static str],
    /// What is copied there: the settings the tool would otherwise ask its user for.
    pub copied: &'static [&'static str],
}

/// How to start the tool for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// A signal to the direct child and a bounded wait in milliseconds before group termination.
    pub before_stop: Option<(&'static str, u64)>,
    pub program: String,
    pub args: Vec<String>,
    /// Set on top of the environment the tool inherits.
    pub env: Vec<(String, String)>,
    /// Append the turn input file path to the arguments and give the tool null stdin.
    pub prompt_as_file: bool,
    /// Prompt bytes for the turn input file or the tool’s standard input.
    pub stdin: Vec<u8>,
}

/// A reply while it is being written: shown to whoever is watching, never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveReply {
    /// The id the finished reply will have, so a client replaces one with the other.
    pub id: String,
    pub text: String,
}

/// What a stretch of a tool's output means.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    /// The tool named its own session.
    Bound {
        backend_session: String,
    },
    /// The tool is doing something else now.
    Moved(Activity),
    /// A whole message of the agent's.
    Reply(Reply),
    /// A tool call started, or ended.
    Tool(ToolCall),
    /// Something the user should be told that the agent did not say.
    Notice(Notice),
    Live(LiveReply),
    /// Something of the turn as it runs, for those who watch it: a message or a thought as it
    /// stands, a tool call, what a tool returned. Shown and never stored
    /// (`docs/live-items.md`).
    Glimpse(Glimpse),
    /// The model the tool says it runs on.
    Model(String),
    /// What the tool says the turn took in and gave out, in tokens.
    Usage {
        tokens_in: u64,
        tokens_out: u64,
    },
    /// What the tool says its whole conversation has taken in and given out so far, where
    /// that is all it says at a turn's end (Codex: the count goes on from turn to turn of one
    /// thread). The turn's own share is the difference from what was said at the end of the
    /// turn before, in the same conversation.
    Total {
        tokens_in: u64,
        tokens_out: u64,
    },
    /// How many tokens the tool's conversation holds now, where the tool says so with an
    /// answer: how full it is.
    Context {
        tokens: u64,
    },
    /// The tool said how its turn went, in a result of its own: a failure after this is one
    /// the tool told, not a process that ended without a word.
    Concluded,
    /// The tool's own record that it made its conversation shorter, with the sizes it says
    /// (`clarp_kernel::compaction::boundary`). What it means is the actor's to say: only of the
    /// turn the user asked for it in.
    Compacted(clarp_kernel::compaction::Boundary),
    /// What the tool says of its account's windows as it runs: how much of each is used and
    /// when it begins anew, in the tool's own words ([`limits`] reads them). The newest of a
    /// turn is told with the turn's end.
    Limits(serde_json::Value),
    /// What the tool says its conversation has cost so far, in millionths of a dollar: the
    /// running total of its session, not the turn's share (Claude Code's `total_cost_usd`,
    /// which it carries over when it continues a session). The actor tells the turn's share.
    Cost {
        micros: u64,
    },
    /// What OpenCode measured for the steps of each provider in this turn.
    ProviderUsage(Vec<clarp_kernel::usage::ProviderUse>),
    /// The charge for this turn alone.
    TurnCost {
        micros: u64,
    },
    /// The account the turn ran on is out of usage until this time, in milliseconds since
    /// the epoch: the tool said so when it refused the turn. Told just before the turn's end,
    /// which says that the account is out.
    OutUntil {
        at_ms: i64,
    },
    /// The tool must not go on: it is stopped at once. How the turn ended is still told by
    /// [`Signal::Ended`] when the process is gone, in the interpreter's words, whatever ended
    /// it. A Codex agent bound to a provider of its own whose Codex named another
    /// ([`own_provider`]).
    Halt,
    /// The tool said in its own end-of-turn line that the turn completed, and nothing of the
    /// turn runs on: no tool call, no work it left running in the background. Everything
    /// the turn said has been told before this. Its process is still there and ends by
    /// itself a moment later (Claude Code uploads what it counted first, for up to a few
    /// seconds); [`Signal::Ended`] still follows when it is gone. The actor may end the turn
    /// for the user here, when nothing else of the turn is owed.
    Answered,
    /// The tool process is gone, and this is how the turn went.
    Ended(RunOutcome),
}

/// What the lines of one turn mean. One interpreter reads one turn's spool, from its first record.
pub trait Interpreter: Send {
    /// Speech markup for an opted-in reply, independent of the stored transcript.
    /// By default only explicit speech blocks are voiced.
    fn speech_text<'a>(&self, reply: &'a str) -> std::borrow::Cow<'a, str> {
        std::borrow::Cow::Borrowed(reply)
    }

    /// Takes the next record. What it means is added to `out`, in order.
    fn on_record(&mut self, record: &Record, out: &mut Vec<Signal>);
}

pub trait Backend: Send + Sync {
    /// The name this backend has in configuration and on the wire.
    fn id(&self) -> &'static str;

    /// A card that shares another harness's binary, runner and sign-in store.
    fn runs_through(&self) -> Option<&'static str> {
        None
    }

    fn launch(&self, spec: &TurnSpec) -> Launch;

    /// The named session is usable as soon as the tool starts, even if it prints nothing.
    fn binds_at_spawn(&self) -> bool {
        false
    }

    /// How a running turn of this tool takes another message of the user's: the one place
    /// the Host and the actor ask whether, and how, a message is offered to a running turn.
    fn steers(&self) -> Steers {
        Steers::No
    }

    /// The blocks of a message given to a running turn that was not told how to speak, when
    /// the message asks for its answer to be spoken: the words with what the turn would have
    /// been told at its launch. A tool told before its prompt is told so again, between the
    /// marks that let its own record give back the user's words (`told::unheaded`).
    fn steered_with_speech(
        &self,
        told: &clarp_kernel::told::Turn,
        session: &str,
        text: &str,
    ) -> Vec<String> {
        let head = told.at_head(session);
        vec![clarp_kernel::told::headed(&head, None, text)]
    }

    /// Whether this message can go to a running turn as it is. A message the tool would be
    /// given as more than its words waits for a turn of its own.
    fn steers_message(&self, text: &str) -> bool {
        !text.trim().is_empty() && self.steers() != Steers::No
    }

    /// Whether a steered message may also carry `/uploads/` attachments (images/links) directly
    /// into the running turn rather than waiting for a turn of its own.
    fn steers_attachments(&self) -> bool {
        false
    }

    /// Whether the tool keeps a record of its own of the messages it read, beside its output:
    /// a message given to a running turn then names the tool's process and session, so that a
    /// Host that restarts fences that process and reads the record ([`Backend::followups_read`]).
    /// For any other tool the spool is the record: a message it took and did not yet say it
    /// took when it died is unread, and runs as a turn of its own.
    fn records_reads(&self) -> bool {
        false
    }

    /// The messages given to a turn that the tool's own record says it read, where its output
    /// may not say so ([`Backend::records_reads`]). `None` where there is no such record, or it
    /// could not be read.
    fn followups_read(
        &self,
        _owner: &clarp_kernel::steering::InputOwner,
        _cwd: &Path,
        _session: &str,
        _waiting: &std::collections::BTreeSet<String>,
    ) -> Option<std::collections::BTreeMap<String, past::ReadFollowup>> {
        None
    }

    /// Whether this line the tool printed is its own end of the turn, however the turn went:
    /// a turn that was stopped ends for the user here, before its process is gone. Only a
    /// tool that prints such a line when asked to stop says so (Claude Code's `result`).
    fn ends_turn(&self, _line: &str) -> bool {
        false
    }

    /// The interpreter of one turn's output. `name` is a name for the turn that no other turn
    /// of any agent on any Host has: what the interpreter builds the ids of its pieces from
    /// when the tool gives it none. (A turn's number is not such a name: an agent that moves
    /// to another Host starts counting again there.)
    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter>;

    /// How many tokens a conversation of this tool can hold, for a tool whose conversations
    /// fill up and are compacted where the user can see it. `None` for a tool that manages
    /// its context on its own: there is no gauge to show.
    fn context_window(&self) -> Option<u64> {
        None
    }

    /// Whether this backend can fork an active session into a read-only conversation fork
    /// without mutating the source session (issue 891).
    fn supports_conversation_fork(&self) -> bool {
        false
    }

    /// Plain reason conversation forks are unavailable on this backend, if unsupported.
    fn conversation_fork_unsupported_reason(&self) -> Option<&'static str> {
        if self.supports_conversation_fork() {
            None
        } else {
            Some("backend does not support session forking")
        }
    }

    /// Transforms a normal [`Launch`] into a read-only conversation fork launch.
    fn apply_conversation_fork(
        &self,
        _launch: &mut Launch,
        _first_turn: bool,
        _fork_session: &str,
        _edit_guard: &str,
    ) {
    }

    /// The message that makes the tool shorten its own conversation in a turn of its own,
    /// in which it says nothing, where it has one. It is sent as it is, with nothing of the
    /// Host's beside it: a word more and the tool would take it for something to answer.
    fn shortens_with(&self) -> Option<&'static str> {
        None
    }

    /// Whether the tool still has the conversation of this name. A tool that lets go of old
    /// conversations would begin an empty one under the name of one it has no more, without
    /// a word: the Host asks first, and continues such a conversation in a new one that
    /// opens with its own record of the old.
    fn keeps(&self, _session: &str) -> bool {
        true
    }

    /// How long a message this tool takes may be, in bytes, where it takes its message on
    /// its command line: a machine takes no word of a command longer than 128 KiB, and what
    /// the Host says with the message comes on top. `None`: as long as it likes.
    fn message_most(&self) -> Option<usize> {
        None
    }

    /// How hard this tool can be told to think: the efforts an agent of it may be set to.
    /// Empty for a tool that takes none.
    fn efforts(&self) -> &'static [&'static str] {
        &[]
    }

    /// The file this tool keeps its login in, for a user whose home is `home`: the file
    /// that is another one after someone has put another account in place. `None` for a
    /// tool that has no login.
    fn login_file(&self, _home: &Path) -> Option<PathBuf> {
        None
    }

    /// How to start the tool for one question: it answers once and keeps no conversation
    /// of it. The question is read on standard input, never from the command line, which
    /// everybody on the machine can read. `None` for a tool that cannot be asked so.
    fn once(&self, _question: &Question) -> Option<Launch> {
        None
    }

    /// The answer in what the tool printed for one question. `Err`: why there is none.
    fn answered(&self, printed: &str) -> Result<String, String> {
        Ok(printed.to_string())
    }

    /// How to start the tool to read something it must not act on: with nothing to act
    /// with. `None` for a tool that has no such way; it is then asked as for any question
    /// ([`Backend::once`]), in a directory of its own.
    fn reads(&self, _reading: &Reading) -> Option<Apart> {
        None
    }

    /// What the tool needs of its user's home to answer one question in a home of its own
    /// ([`Backend::once`], [`Backend::reads`]). `None`: it answers in its user's home.
    fn own_home(&self) -> Option<OwnHome> {
        None
    }
}

/// The environment variable that names Claude Code's program, when it is not `claude` on the path.
pub const CLAUDE_PROGRAM_ENV: &str = "CLARP_CLAUDE_PROGRAM";
/// The same for Codex.
pub const CODEX_PROGRAM_ENV: &str = "CLARP_CODEX_PROGRAM";
/// The same for Antigravity.
pub const AGY_PROGRAM_ENV: &str = "CLARP_AGY_PROGRAM";

/// The old execution id is still stored in journals written before ACP became
/// Antigravity's only transport.
pub const LEGACY_AGY: &str = "agy";

/// Resolve old Antigravity selections to the backend used for new work.
pub fn canonical_id(id: &str) -> &str {
    match id {
        LEGACY_AGY | "antigravity" | "antigravity-acp" | "agy_acp" => agy_acp::ID,
        other => other,
    }
}

/// Read and finish attempts already owned by a standalone Antigravity shim.
/// New selections must go through [`by_id`].
pub fn legacy_agy() -> Arc<dyn Backend> {
    Arc::new(agy::Agy::with_program(
        named(AGY_PROGRAM_ENV).unwrap_or_else(|| LEGACY_AGY.to_string()),
    ))
}

/// The program an environment variable names, when it names one.
fn named(variable: &str) -> Option<String> {
    std::env::var(variable)
        .ok()
        .filter(|program| !program.trim().is_empty())
}

/// Every program a person installs that a backend starts: the backend's name, the environment
/// variable that names the program instead, and the name it is found by on the path. One table,
/// so that whatever must know every program (a test that keeps a Host from the machine's own)
/// cannot miss one added later.
pub const PROGRAMS: &[(&str, &str, &str)] = &[
    ("claude", CLAUDE_PROGRAM_ENV, "claude"),
    ("codex", CODEX_PROGRAM_ENV, "codex"),
    ("agy-acp", AGY_PROGRAM_ENV, "agy"),
    ("grok", "CLARP_GROK_PROGRAM", "grok"),
    ("opencode", "CLARP_OPENCODE_PROGRAM", "opencode"),
    ("deepseek", "CLARP_OPENCODE_PROGRAM", "opencode"),
    ("muse", "CLARP_MUSE_PROGRAM", "muse"),
];

/// The program a tool is started as: the one its environment variable names, else the
/// tool's own name, found on the path. `None` for what is no tool a person installs.
pub fn program(id: &str) -> Option<String> {
    let &(_, variable, name) = PROGRAMS
        .iter()
        .find(|(tool, _, _)| *tool == canonical_id(id))?;
    Some(named(variable).unwrap_or_else(|| name.to_string()))
}

/// The backend with this name, as built in.
pub fn by_id(id: &str) -> Option<Arc<dyn Backend>> {
    match canonical_id(id) {
        "claude" => Some(Arc::new(match named(CLAUDE_PROGRAM_ENV) {
            Some(program) => claude::Claude::with_program(program),
            None => claude::Claude::new(),
        })),
        "codex" => Some(Arc::new(match named(CODEX_PROGRAM_ENV) {
            Some(program) => codex::Codex::with_program(program),
            None => codex::Codex::new(),
        })),
        "agy-acp" => Some(Arc::new(match named(AGY_PROGRAM_ENV) {
            Some(program) => agy_acp::AgyAcp::with_program(program),
            None => agy_acp::AgyAcp::new(),
        })),
        "grok" | "muse" => Some(Arc::new(grok_muse::Adapter {
            tool: if id == "grok" {
                clarp_kernel::grok_muse::Tool::Grok
            } else {
                clarp_kernel::grok_muse::Tool::Muse
            },
            program: program(id)?,
        })),
        "opencode" | "deepseek" => Some(Arc::new(opencode::OpenCode(
            if id == "opencode" {
                "opencode"
            } else {
                "deepseek"
            },
            program(id)?,
        ))),
        "gateway" => Some(Arc::new(gateway::Gateway)),
        "scripted" => Some(Arc::new(scripted::Scripted::echo())),
        _ => None,
    }
}

/// Codex for one agent bound to a provider of its own ([`own_provider`]): it runs in that
/// agent's Codex home, on that provider, and reads that home's rollouts.
pub fn codex_bound(own: own_provider::OwnProvider) -> Arc<dyn Backend> {
    let program = program("codex").unwrap_or_else(|| "codex".to_string());
    Arc::new(codex::Codex::bound(program, own))
}

/// Antigravity over ACP for one agent bound to a profile and provider of its own
/// ([`own_provider::AgyOwnProvider`]): it runs with isolated `--gemini-dir`, `--app-data-dir`,
/// and validated profile credentials, never falling back to the machine's own profile.
pub fn agy_acp_bound(own: own_provider::AgyOwnProvider) -> Arc<dyn Backend> {
    let program = program("agy").unwrap_or_else(|| "agy".to_string());
    Arc::new(agy_acp::AgyAcp::bound(program, own))
}

/// The program whose store a backend keeps its conversations in: the one it runs through, else
/// its own. `None` for no backend of this Host.
pub fn store_of(id: &str) -> Option<&'static str> {
    by_id(id).map(|backend| backend.runs_through().unwrap_or(backend.id()))
}

/// The retirement of a legacy Antigravity agent keeps the native conversation
/// when ACP uses the same profile. Across profiles, Transit carries the Host's record.
pub fn same_store(from: &str, to: &str) -> bool {
    matches!((from, to), (LEGACY_AGY, agy_acp::ID)) && clarp_acp::agy::profile().is_none()
}

/// The context window of the backend with this name, when it declares one.
pub fn context_window(id: &str) -> Option<u64> {
    by_id(id).and_then(|backend| backend.context_window())
}

/// Model-accurate context window in tokens for `(backend, model)` across all known backends
/// (issue 869). Uses the backend's model catalogue when available, falling back to the backend's
/// default window.
pub fn context_window_for_model(id: &str, model: &str) -> Option<u64> {
    by_id(id)?;
    u64::try_from(transit::context_tokens(id, model)).ok()
}

/// Whether the backend with this id supports read-only conversation forks (issue 891).
pub fn supports_conversation_fork(id: &str) -> bool {
    by_id(id).is_some_and(|backend| backend.supports_conversation_fork())
}

/// Plain reason conversation forks are unavailable for the backend with this id, when unsupported.
pub fn conversation_fork_unsupported_reason(id: &str) -> Option<&'static str> {
    by_id(id).and_then(|backend| backend.conversation_fork_unsupported_reason())
}

/// The efforts an agent of the backend with this name may be set to.
pub fn efforts(id: &str) -> &'static [&'static str] {
    by_id(id).map_or(&[], |backend| backend.efforts())
}

/// How many signs of what a tool gave back the Host keeps with the call, of every tool: what
/// is past it is left out, with a mark ([`shorten`]).
pub const TOOL_OUTPUT_KEPT: usize = 4_000;

/// The first `max` characters of a text, with a mark when something was left out.
pub(crate) fn shorten(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_string(),
        Some((cut, _)) => format!("{}…", &text[..cut]),
    }
}

/// The last lines a tool wrote to its standard error: what there is to say when it fails.
#[derive(Debug, Default)]
pub(crate) struct ErrorTail {
    lines: std::collections::VecDeque<String>,
}

impl ErrorTail {
    const LINES: usize = 20;
    const CHARS: usize = 600;

    pub(crate) fn push(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        if self.lines.len() == Self::LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line.to_string());
    }

    pub(crate) fn text(&self) -> Option<String> {
        if self.lines.is_empty() {
            return None;
        }
        let joined = self.lines.iter().cloned().collect::<Vec<_>>().join("\n");
        Some(shorten(&joined, Self::CHARS))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Every tool of the table names its program by a variable of its own and has a name it is
    /// found by on the path; each is a backend; nothing that is not one has a program. (What
    /// the variable makes of the program is in the Host's tests, which start a process with it.)
    #[test]
    fn every_program_of_the_table_has_its_variable_and_its_default() {
        let ids: Vec<&str> = PROGRAMS.iter().map(|(id, _, _)| *id).collect();
        assert_eq!(
            ids,
            [
                "claude", "codex", "agy-acp", "grok", "opencode", "deepseek", "muse"
            ]
        );
        for (id, variable, name) in PROGRAMS {
            assert!(
                variable.starts_with("CLARP_") && variable.ends_with("_PROGRAM"),
                "{id}: {variable}"
            );
            assert!(!name.is_empty() && !name.contains('/'), "{id}: {name}");
            assert!(by_id(id).is_some(), "{id} is no backend");
            assert!(program(id).is_some(), "{id}");
        }
        assert_eq!(
            [CLAUDE_PROGRAM_ENV, CODEX_PROGRAM_ENV, AGY_PROGRAM_ENV],
            [PROGRAMS[0].1, PROGRAMS[1].1, PROGRAMS[2].1]
        );
        // The two OpenCode cards are the one program. The old Antigravity id
        // remains usable wherever the binary itself is needed.
        let (opencode, deepseek) = (PROGRAMS[4], PROGRAMS[5]);
        assert_eq!((opencode.1, opencode.2), (deepseek.1, deepseek.2));
        assert_eq!(program("agy"), program("agy-acp"));
        for id in ["scripted", "zoxide", "", "Claude"] {
            assert_eq!(program(id), None, "{id}");
        }
    }

    #[test]
    fn the_built_in_backends_are_found_by_name() {
        assert_eq!(by_id("claude").unwrap().id(), "claude");
        assert_eq!(by_id("codex").unwrap().id(), "codex");
        assert_eq!(
            (context_window("claude"), context_window("codex")),
            (Some(1_000_000), None),
            "Codex compacts on its own: there is no gauge to show"
        );
        assert_eq!(by_id("agy").unwrap().id(), "agy-acp");
        assert_eq!(by_id("antigravity").unwrap().id(), "agy-acp");
        assert_eq!(legacy_agy().id(), "agy");
        assert_eq!(efforts("agy"), ["low", "medium", "high"]);
        assert_eq!(by_id("agy-acp").unwrap().id(), "agy-acp");
        assert_eq!(efforts("agy-acp"), efforts("agy"));
        assert_eq!(by_id("scripted").unwrap().id(), "scripted");
        assert!(by_id("nobody").is_none());
    }

    #[test]
    fn antigravity_and_antigravity_over_acp_keep_one_store() {
        assert_eq!(
            same_store("agy", "agy-acp"),
            clarp_acp::agy::profile().is_none()
        );
        assert!(!same_store("agy-acp", "agy"));
        // One program, but not approved to share a conversation: it still carries.
        assert!(!same_store("opencode", "deepseek") && !same_store("deepseek", "opencode"));
        for (from, to) in [
            ("agy", "agy"),
            ("agy", "claude"),
            ("agy-acp", "codex"),
            ("agy", "nobody"),
        ] {
            assert!(!same_store(from, to), "{from} -> {to}");
        }
        assert_eq!(store_of("agy-acp"), Some("agy"));
        assert_eq!(store_of("nobody"), None);
    }

    #[test]
    fn a_text_is_shortened_at_a_character_not_in_the_middle_of_one() {
        assert_eq!(shorten("hello", 5), "hello");
        assert_eq!(shorten("hello", 4), "hell…");
        assert_eq!(shorten("blåbær", 3), "blå…");
        assert_eq!(shorten("", 0), "");
    }

    #[test]
    fn the_error_tail_keeps_the_last_lines_only() {
        let mut tail = ErrorTail::default();
        assert_eq!(tail.text(), None);
        tail.push("   ");
        for n in 0..30 {
            tail.push(&format!("line {n}"));
        }
        let text = tail.text().unwrap();
        assert!(text.starts_with("line 10\n") && text.ends_with("line 29"));
    }
}
