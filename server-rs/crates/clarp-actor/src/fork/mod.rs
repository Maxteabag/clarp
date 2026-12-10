//! The agent's conversation fork (issue 718).
//!
//! In Conversation view, while the agent's own session works on a turn for other agents, a
//! message of the user's need not wait for it. The Host copies the tool's session (Claude
//! Code's `--fork-session`, which keeps the context the provider has cached) and that copy,
//! the fork, answers the user at once in the same chat, as the agent. Further messages of the
//! user's go to the same fork. The agent's own session's next turn opens with a short note of
//! what the user said and what the fork answered and did; the fork's session is then closed
//! and never used again.
//!
//! The kernel knows a message the fork takes as a follow-up reserved for another process of
//! the agent (`Command::Join`, as a steered message is): it waits in the queue, no turn of the
//! agent's own takes it, and the agent's own turn gives it back when it ends. The fork reads
//! it (`JoinRead`, which writes it into the conversation) only once its tool has begun to
//! answer. A fork that cannot start, or fails before that, leaves the message where it was:
//! it runs as it would have without a fork. Nothing is lost and nothing runs twice.
//!
//! What the fork is, is one record of the log (`kind::FORK`, keyed [`kind::FORK_LANE`]),
//! written in the same append as what the fork said and how far its spool was read, so a
//! Host that starts again follows a fork that ran on.

use std::collections::HashMap;
use std::path::PathBuf;

use clarp_backend::{Interpreter, Signal, TurnSpec};
use clarp_kernel::agent::Command;
use clarp_kernel::conversation::{Entry, Message, ToolCall, ToolStatus, TurnEnd};
use clarp_kernel::failures;
use clarp_kernel::journal::{Batch, kind};
use clarp_kernel::spoken::lines_of;
use clarp_kernel::steering::{Join, Stage as JoinStage};
use clarp_kernel::tools::summarize;
use clarp_kernel::turn::{Activity, RunOutcome, Turn, TurnId};
use clarp_spool::{Entry as Line, ShimEvent, SpoolReader};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    Action, Actor, ActorError, Outputs, ShimOrder, WINDOW, attempt_of, conversation, ending_notice,
    follow, io_error, kept, record_item, said, steering, turn_name, write_whole, written,
};

/// What a fork's tool is started with in its environment. The Host's own tools refuse, when
/// they see it, what a fork must not start: helpers, background jobs, new agents.
pub const FORK_ENV: &str = "CLARP_FORK";

/// The attempt a fork's turn runs as. Its spool, input and socket are never those of the
/// turn's own attempts, which its message runs as when the fork gives it back.
pub const FORK_ATTEMPT: u32 = 1_001;

/// How much of what was said a note keeps of each thing.
const SHORT: usize = 600;

/// What a fork's turn is told after the user's words. After them, so that everything before
/// is what the agent's own session has cached.
pub const BRIEF: &str = "<system-reminder>\nYou are a short-lived fork of your own session. \
Your main session is busy with a turn for other agents; the user wrote to you meanwhile, and \
you answer them now, here, as yourself. Keep it short. You may read files and state, tell the \
user with clarp-admin tell-user, and relay work to other agents with clarp-admin prompt. The \
Host refuses you file edits, helpers, background jobs and new agents. Do not start builds, \
installs or other long work either. If something needs them, say so: your main session is told \
what was said and done here before its next turn, and takes it up then.\n</system-reminder>";

/// The tools of Claude Code that change files. A fork's are refused by a hook of its own: two
/// sessions editing one working tree is what a fork must never do. A hook, and not a list of
/// tools the tool is not given (`--disallowedTools`): that list changes the request, and the
/// fork would read its whole conversation again without the provider's cache, the opposite of
/// answering at once (`skills/clarp-status-fork`).
pub const EDIT_TOOLS: &str = "Edit|Write|MultiEdit|NotebookEdit";

/// The settings a fork's tool is started with on top of the agent's own: a hook that refuses
/// every tool of [`EDIT_TOOLS`] (exit 2 tells Claude Code why, and the tool does not run). The
/// Host merges its own hooks into the same settings.
pub fn edit_guard() -> serde_json::Value {
    json!({"hooks": {"PreToolUse": [{
        "matcher": EDIT_TOOLS,
        "hooks": [{
            "type": "command",
            "command": "echo 'A conversation fork may not edit files. Say what is to change: the main session is told.' >&2; exit 2",
            "timeout": 3,
        }],
    }]}})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Stage {
    /// Reserved for the fork; it waits for the fork's turn before it to end.
    Waiting,
    /// The fork's tool runs for it.
    Running,
    /// The fork answered it, or began to: it is in the conversation, and in the note.
    Answered,
    /// The fork gave it back unread: it is the agent's own again.
    GivenBack,
}

/// One message of the user's that the fork took.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Asked {
    turn: u64,
    message_seq: u64,
    stage: Stage,
    /// The fork's tool has begun to answer it: the message is in the conversation.
    #[serde(default)]
    read: bool,
    /// How far the spool of its turn is in the log.
    #[serde(default)]
    offset: u64,
    /// The row that closes its turn so far.
    #[serde(default)]
    last_row: String,
    /// What the fork's turn has said that the work after it decides on, by the rules of the
    /// agent's own turn. Its fields sit in this record as they always did.
    #[serde(flatten)]
    open: said::Unfollowed,
    /// For the note: what the user said, what the fork answered last, what it did.
    #[serde(default)]
    said: String,
    #[serde(default)]
    replied: String,
    #[serde(default)]
    did: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed: Option<String>,
    /// The user stopped the fork's turn for it.
    #[serde(default)]
    stopped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Open,
    /// Given to the agent's own session at the start of this turn of its, whose tool has not
    /// started yet: a turn that never runs passes the note on to the next.
    Offered {
        into: u64,
    },
    /// Told to the agent's own session: the tool of this turn of its started with it.
    Merged {
        into: u64,
    },
    /// Nothing came of it that the agent's own session needs to hear.
    Closed,
}

/// The fork as the log has it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    /// The agent's own turn it was forked beside.
    from: u64,
    /// The fork's own session with its tool.
    session: String,
    /// The fork's session exists: its next turn takes it up instead of forking again.
    #[serde(default)]
    begun: bool,
    /// One of its turns failed before it read its message: it takes no more.
    #[serde(default)]
    broken: bool,
    asked: Vec<Asked>,
    state: State,
}

/// The turn of the fork that runs, as the actor reads it.
struct Running {
    turn: TurnId,
    interpreter: Box<dyn Interpreter>,
    message: Message,
    /// The calls of its tool that have not returned yet.
    calls: Vec<ToolCall>,
    first_written: HashMap<String, i64>,
    started_at_ms: i64,
    outcome: Option<RunOutcome>,
    over: bool,
    /// The user stopped it (`POST /stop`): however its tool ends, it was stopped.
    stopped: bool,
    /// The `(persona, session)` pair this fork turn carried, for priming subsequent fork turns.
    primed_with: Option<(String, String)>,
}

/// What the actor holds of its fork.
#[derive(Default)]
pub(super) struct Lane {
    record: Option<Record>,
    running: Option<Running>,
    /// `(fork_session, persona, session)` once the fork's session has been primed.
    primed: Option<(String, String, String)>,
    /// How the fork's last turn ended, for what is shown of it: the status of its end row and
    /// the reason of a failure.
    ended: Option<(TurnId, &'static str, Option<String>)>,
    /// What is shown of the fork's turn while it runs ([`Shown`]).
    shown: Option<Shown>,
    /// Events that go out whatever is shown: those of the moment what is shown changed.
    ready: Vec<serde_json::Value>,
    /// The agent's own turn whose launch waits: a turn of the user's for the fork's turn to
    /// end, and any turn for the process of the turn before it to be gone
    /// ([`super::lingering`]). Its number, its message and its attempt. Its tool is started
    /// then, with the fork's note where there is one.
    deferred: Option<(TurnId, u64, u32)>,
}

/// The fork's turn as those who watch the agent see it (`GET /live` and its events), in a hub
/// of its own: the agent's own turn goes on in its hub meanwhile, and is told beside the
/// fork's as `main_turn`. Neither turn is ended for the other. When one hub takes over from
/// the other, its events are numbered past the other's, so that a client asks for the
/// snapshot instead of mixing the two.
struct Shown {
    turn: TurnId,
    name: String,
    hub: clarp_kernel::live::Hub,
    /// Its events that nobody has taken yet.
    events: Vec<serde_json::Value>,
    /// The `main_turn` last told, `Null` once told that none runs.
    told: Option<serde_json::Value>,
}

/// The operation that tells the agent's own turn beside the fork's (clarp-ios#139): a client
/// that knows it draws it beside the turn; the reducer leaves it alone.
pub const MAIN_TURN_OP: &str = "main_turn";

impl Lane {
    pub(super) fn has_record(&self) -> bool {
        self.record.is_some()
    }

    /// The tool of the agent's own turn `turn` started: a note offered to it is told now, and
    /// the fork is over. The item goes into the append that says the turn started.
    pub(super) fn ran(
        &mut self,
        turn: TurnId,
        t: i64,
    ) -> Result<Option<clarp_ports::log::NewItem>, ActorError> {
        let Some(record) = self
            .record
            .as_mut()
            .filter(|record| record.state == (State::Offered { into: turn.0 }))
        else {
            return Ok(None);
        };
        record.state = State::Merged { into: turn.0 };
        lane_item(record, t).map(Some)
    }
}

fn shortened(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= SHORT {
        return text.to_owned();
    }
    let cut: String = text.chars().take(SHORT).collect();
    format!("{cut}…")
}

/// The note that opens the agent's own next turn: what the fork was told, said and did.
fn note(record: &Record) -> Option<String> {
    let told: Vec<String> = record
        .asked
        .iter()
        .filter(|asked| asked.stage == Stage::Answered)
        .map(|asked| {
            let mut line = format!("- The user said: \"{}\"", asked.said);
            if !asked.replied.is_empty() {
                line.push_str(&format!("\n  The fork replied: \"{}\"", asked.replied));
            }
            if !asked.did.is_empty() {
                line.push_str(&format!("\n  It did: {}", asked.did.join("; ")));
            }
            if asked.stopped {
                line.push_str(if asked.replied.is_empty() && asked.did.is_empty() {
                    "\n  The user stopped it before the fork answered."
                } else {
                    "\n  The user stopped the fork while it answered."
                });
            } else if let Some(why) = &asked.failed {
                line.push_str(&format!(
                    "\n  It could not finish ({why}): this message is yours to answer."
                ));
            }
            line
        })
        .collect();
    if told.is_empty() {
        return None;
    }
    Some(format!(
        "<system-reminder>\nWhile you were busy with a turn for other agents, a short-lived fork \
of this session answered the user in this chat, as you. What it said and did is yours: do not \
answer it again unless something is left to do.\n{}\n</system-reminder>",
        told.join("\n")
    ))
}

fn lane_item(record: &Record, now_ms: i64) -> Result<clarp_ports::log::NewItem, ActorError> {
    record_item(kind::FORK, kind::FORK_LANE.to_string(), record, now_ms)
}

/// The fork has begun to answer its message: the message enters the conversation now, in the
/// append that holds the first thing the fork said. `false`: the agent's own turn has taken
/// the message back, and nothing of the fork's is written.
fn read_now(
    batch: &mut Batch<'_>,
    asked: &mut Asked,
    (message, session): (&Message, &str),
    out: &mut Outputs,
    t: i64,
) -> Result<bool, ActorError> {
    if asked.read {
        return Ok(true);
    }
    let turn = TurnId(asked.turn);
    if batch.command(Command::JoinRead { turn }, t).is_err() {
        return Ok(false);
    }
    asked.read = true;
    asked.last_row = message.id.clone();
    // Which session the turn's rows come from, for whoever reads them, for good.
    batch.item(record_item(kind::FORK, turn_key(turn.0), &session, t)?);
    steering::queue_started(batch, out, turn, message);
    Ok(true)
}

/// The key under which the session of a turn the fork answered is kept.
pub(crate) fn turn_key(turn: u64) -> String {
    format!("fork-turn-{turn}")
}

impl Actor {
    /// The session each row of a page comes from: what a reply says of itself, the fork's for
    /// a turn the fork answered, and else the session the agent's turn ran in. One look by
    /// key for each turn of the page.
    pub(super) fn with_sessions(
        &self,
        mut page: conversation::Page,
    ) -> Result<conversation::Page, ActorError> {
        let mut forked: HashMap<u64, Option<String>> = HashMap::new();
        for row in &mut page.entries {
            if let Entry::Reply(reply) = &row.entry
                && let Some(session) = &reply.backend_session
            {
                row.session = Some(session.clone());
                continue;
            }
            let Some(turn) = row.turn_number else {
                continue;
            };
            // A turn the fork answered has its key only where the agent ever had a fork: its
            // record is written before any such key and never taken away. An agent without
            // one is asked nothing.
            if let std::collections::hash_map::Entry::Vacant(slot) = forked.entry(turn) {
                let session = match self.fork.record.as_ref() {
                    Some(_) => self.recorder.log().find(&turn_key(turn))?,
                    None => None,
                };
                let session =
                    session.and_then(|item| serde_json::from_slice::<String>(&item.body).ok());
                slot.insert(session);
            }
            row.session = match &forked[&turn] {
                Some(session) => Some(session.clone()),
                None => self.recorder.turn_session(turn).map(str::to_owned),
            };
        }
        Ok(page)
    }

    fn fork_socket(&self, turn: TurnId) -> PathBuf {
        self.profile.socket_path_of(turn, FORK_ATTEMPT)
    }

    /// Whether this attempt of this turn is the fork's that runs.
    pub(super) fn fork_follows(&self, turn: TurnId, attempt: u32) -> bool {
        attempt == FORK_ATTEMPT
            && self
                .fork
                .running
                .as_ref()
                .is_some_and(|running| running.turn == turn)
    }

    /// The trace of the fork's turn that runs, when it is `turn`: its tools may leave the
    /// user a note as any turn's may.
    pub(super) fn fork_trace(&self, turn: u64) -> Option<String> {
        let running = self.fork.running.as_ref()?;
        (running.turn.0 == turn).then(|| running.message.trace_id.clone().unwrap_or_default())
    }

    /// The agent's own turn beside which a fork could answer the user now: one whose tool
    /// runs and works for other agents, of an agent whose tool is Claude Code, with a session
    /// to copy and a fork that did not break. `None`: no fork answers now.
    pub fn fork_beside(&self) -> Result<Option<TurnId>, ActorError> {
        if self.backend.id() != "claude" {
            return Ok(None);
        }
        let agent = self.recorder.agent();
        let Some(live) = agent.live().filter(|live| live.has_process()) else {
            return Ok(None);
        };
        if agent.stopping().is_some() || agent.backend_session().is_none() {
            return Ok(None);
        }
        if self.audience_of(live.id())? != clarp_kernel::coordination::AGENTS {
            return Ok(None);
        }
        let broken = self.fork.record.as_ref().is_some_and(|record| {
            record.broken && matches!(record.state, State::Open | State::Offered { .. })
        });
        Ok((!broken).then_some(live.id()))
    }

    /// Whether a fork can answer this message: words, and not said in a call.
    pub fn fork_answers(message: &Message) -> bool {
        message.call.is_none() && !message.text.trim().is_empty()
    }

    /// Whether a message of the user's that waits is taken by the agent's fork, which answers
    /// it at once: only while the agent's own turn works for other agents, and only for an
    /// agent whose tool is Claude Code. The Host decides beforehand whether the agent may fork
    /// at all (its setting, the chat's view). `false`: nothing changed, and the message is
    /// what it would have been without a fork.
    pub fn fork_take(&mut self, turn: TurnId, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let no = || Ok((false, Outputs::default()));
        let Some(main) = self.fork_beside()? else {
            return no();
        };
        let Some(message_seq) = self
            .recorder
            .agent()
            .waiting()
            .find(|waiting| waiting.id == turn)
            .map(|waiting| waiting.message_seq)
        else {
            return no();
        };
        let message = self.message_at(message_seq)?;
        if !Self::fork_answers(&message) {
            return no();
        }
        let mut record = match self.fork.record.clone() {
            // A note not yet told (offered to a turn whose tool has not started) stays with
            // the fork, which takes the user's words again; it is offered anew.
            Some(mut record) if matches!(record.state, State::Open | State::Offered { .. }) => {
                record.state = State::Open;
                record
            }
            _ => {
                let name = format!(
                    "fork:{}:{}:{}:{}",
                    self.profile.agent_id, self.profile.conversation_id, main.0, turn.0
                );
                let Some(session) = clarp_kernel::takeover::prompt_uuid(&name) else {
                    return no();
                };
                Record {
                    from: main.0,
                    session,
                    begun: false,
                    broken: false,
                    asked: Vec::new(),
                    state: State::Open,
                }
            }
        };
        if record.broken {
            return no();
        }
        let uuid = clarp_kernel::takeover::attempt_prompt_uuid(
            &self.profile.agent_id,
            turn.0,
            message.trace_id.as_deref(),
            FORK_ATTEMPT,
        );
        let join = Join {
            into: main,
            uuid,
            recovery: None,
            together: false,
        };
        record.asked.push(Asked {
            turn: turn.0,
            message_seq,
            stage: Stage::Waiting,
            read: false,
            offset: 0,
            last_row: String::new(),
            open: said::Unfollowed::default(),
            said: shortened(&message.text),
            replied: String::new(),
            did: Vec::new(),
            failed: None,
            stopped: false,
        });
        let mut batch = self.recorder.batch();
        if batch.command(Command::Join { turn, join }, now_ms).is_err() {
            return no();
        }
        batch.item(lane_item(&record, now_ms)?);
        batch.commit()?;
        self.fork.record = Some(record);
        let mut out = Outputs::default();
        self.fork_next(&mut out, now_ms)?;
        Ok((true, out))
    }

    /// Starts the fork's next turn, when it has a message waiting and nothing runs.
    fn fork_next(&mut self, out: &mut Outputs, now_ms: i64) -> Result<(), ActorError> {
        if self.fork.running.is_some() {
            return Ok(());
        }
        let Some(mut record) = self
            .fork
            .record
            .clone()
            .filter(|record| record.state == State::Open && !record.broken)
        else {
            return Ok(());
        };
        let joins = self.recorder.agent().joins();
        let Some(index) = record.asked.iter().position(|asked| {
            asked.stage == Stage::Waiting
                && joins
                    .get(&TurnId(asked.turn))
                    .is_some_and(|join| join.stage == JoinStage::Pending)
        }) else {
            return Ok(());
        };
        let turn = TurnId(record.asked[index].turn);
        let message = self.message_at(record.asked[index].message_seq)?;
        // The first turn copies the agent's own session; the next take up the copy.
        let resumed = if record.begun {
            Some(record.session.clone())
        } else {
            self.recorder.agent().backend_session().map(str::to_owned)
        };
        let told = self.profile.told.as_ref();
        let (include_guidance, include_whose) = if !record.begun {
            (true, true)
        } else if let Some(told) = told {
            match &self.fork.primed {
                Some((fork_session, persona, session)) if fork_session == &record.session => (
                    false,
                    persona != &told.persona || session != &self.profile.session,
                ),
                _ => (true, true),
            }
        } else {
            (true, true)
        };
        let primed_with = told.map(|told| (told.persona.clone(), self.profile.session.clone()));
        // The agent's own model and effort: what its session's cache was made with.
        let preferences = self.launch_preferences(&message);
        let mut launch = self.backend.launch(&TurnSpec {
            agent_id: self.profile.agent_id.clone(),
            session: self.profile.session.clone(),
            turn: turn.0,
            attempt: FORK_ATTEMPT,
            trace_id: message.trace_id.clone(),
            takeover: None,
            cwd: self.profile.cwd.clone(),
            prompt: format!("{}\n\n{BRIEF}", message.text),
            backend_session: resumed,
            new_session: None,
            model: preferences.model.clone(),
            effort: preferences.effort.clone(),
            identity: told.and_then(|told| told.identity.clone()),
            told: told.map(|told| clarp_kernel::told::Turn {
                persona: told.persona.clone(),
                spoken: message.speak.then_some(told.sound),
                call: None,
                text_ack: self.text_turn_ack(&message),
                intention: None,
                include_guidance,
                include_whose,
            }),
        });
        self.backend.apply_conversation_fork(
            &mut launch,
            !record.begun,
            &record.session,
            &edit_guard().to_string(),
        );
        let stdin_file = self.profile.stdin_path_of(turn, FORK_ATTEMPT);
        write_whole(&stdin_file, &launch.stdin)?;
        record.asked[index].stage = Stage::Running;
        let mut batch = self.recorder.batch();
        batch.item(lane_item(&record, now_ms)?);
        batch.commit()?;
        self.fork.record = Some(record);
        let name = attempt_of(turn_name(&message.id), FORK_ATTEMPT);
        self.fork.running = Some(Running {
            turn,
            interpreter: self.backend.interpreter(turn.0, &name),
            message,
            calls: Vec::new(),
            first_written: HashMap::new(),
            started_at_ms: now_ms,
            outcome: None,
            over: false,
            stopped: false,
            primed_with,
        });
        let env = launch
            .env
            .into_iter()
            .chain(self.profile.tool_env.iter().cloned())
            .chain([(FORK_ENV.to_owned(), "1".to_owned())])
            .collect();
        out.actions.push(Action::Fork(Box::new(ShimOrder {
            before_stop: launch.before_stop,
            opening: None,
            turn,
            attempt: FORK_ATTEMPT,
            spool: self.profile.spool_path_of(turn, FORK_ATTEMPT),
            socket: self.fork_socket(turn),
            stdin_file,
            prompt_as_file: launch.prompt_as_file,
            streams_input: false,
            named_session: None,
            model: preferences.model,
            effort: preferences.effort,
            cwd: self.profile.cwd.clone(),
            program: launch.program,
            args: launch.args,
            env,
        })));
        out.changed.status = true;
        Ok(())
    }

}

mod pump;

mod projection;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
