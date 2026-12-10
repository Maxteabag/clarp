//! Antigravity over the Agent Client Protocol: `agy acp`, driven for one turn by the shim's
//! driver (`clarp-shim agy-acp-turn`, in `clarp-shim/src/agy_acp.rs`).
//!
//! The same program, login and conversations as the `agy` card: an ACP conversation's id is
//! the name of its conversation in Antigravity's own store. What this card adds is the way it
//! is spoken to: the message goes on standard input with no limit of a command line, pictures
//! and sounds go as themselves, the Host's head goes into Antigravity's instructions where it
//! takes an addition to them, and a Stop cancels the prompt in the protocol's own way.
//!
//! The driver prints, one per line, every message Antigravity sends during the turn, as it
//! was sent, and its own lines (`{"clarp": …}`) for what it did: the conversation it opened
//! (`bound`), the model (`model`), a word for the user (`notice`), a permission it answered
//! (`permission`), the answer to the prompt (`prompted`), what failed (`failed`), a Stop it
//! passed on (`cancel`). The interpreter here reads those lines and nothing else:
//!
//! ```text
//! {"clarp":"initialized","agent":{"name":"agy","version":"1.5.15"},"prompt":{"image":true},"appends":true}
//! {"clarp":"bound","session":"…","resumed":true,"uuid":"…"}
//! {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"…","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"…"}}}}
//! {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"…","update":{"sessionUpdate":"tool_call","toolCallId":"…","title":"…","kind":"execute","status":"pending","rawInput":{"CommandLine":"ls"}}}}
//! {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"…","update":{"sessionUpdate":"tool_call_update","toolCallId":"…","status":"completed","rawOutput":{"combinedOutput":"…"}}}}
//! {"clarp":"prompted","uuid":"…","result":{"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":5}}}
//! {"type":"result","subtype":"success","is_error":false,"result":"…","user_message_uuids":["…"]}
//! ```
//!
//! A message the user sends while the turn runs reaches it through the driver's input
//! (`Backend::steers`). The driver says when agy took one (`{"type":"user","isReplay":true,
//! "uuid":…}`), before anything agy says of it, and follows each answer with a result that
//! names the messages it answers: the steering evidence the actor reads
//! (`clarp_kernel::steering`), as it reads Claude Code's. Each answer line names the message
//! it answers (`uuid`; the turn's own is named on `bound`): the turn's outcome is its own
//! message's answer, and its output goes on until every message agy took is answered.

use std::collections::BTreeMap;
mod interpreter;
mod tools;

pub use interpreter::AcpInterpreter;
use interpreter::text_of;


use clarp_acp::agy::{self as shared, Order};
use clarp_acp::schema::{self, PromptResponse, SessionUpdate, StopReason};
use clarp_kernel::conversation::{Notice, Reply, ToolCall, ToolStatus};
use clarp_kernel::live::Glimpse;
use clarp_kernel::takeover::{self, Input};
use clarp_kernel::told;
use clarp_kernel::turn::{Activity, Origin, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::{Value, json};

use crate::agy;
use crate::{
    Apart, Backend, ErrorTail, Interpreter, Launch, LiveReply, OwnHome, Question, Reading,
    SESSION_ENV, Signal, TurnSpec, shorten,
};

use clarp_child::MANAGED_AGY_ENV as MANAGED;

/// The card's name.
pub const ID: &str = "agy-acp";
pub use shared::here as native_store;
/// What the ids of this card's live items begin with. The turn follows it, since agy's own
/// numbering of what it says starts again each turn ([`AcpInterpreter::shown`]).
const SHOWN: &str = "aa";
/// How long the driver has, after a Stop, to cancel the prompt and end agy before the shim
/// ends the whole group: the 5 s cancel wait and agy's bounded exit (2 s + 1 s), with room,
/// well inside the 15 s bar (issue #889).
const STOP_GRACE_MS: u64 = 10_000;

pub struct AgyAcp {
    program: String,
    /// Present for an `agy-acp` agent bound to an isolated profile of its own
    /// ([`crate::own_provider::AgyOwnProvider`]).
    own: Option<crate::own_provider::AgyOwnProvider>,
}

impl AgyAcp {
    pub fn new() -> Self {
        Self::with_program("agy")
    }

    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            own: None,
        }
    }

    pub fn bound(program: impl Into<String>, own: crate::own_provider::AgyOwnProvider) -> Self {
        Self {
            program: program.into(),
            own: Some(own),
        }
    }

    pub fn own(&self) -> Option<&crate::own_provider::AgyOwnProvider> {
        self.own.as_ref()
    }
}

impl Default for AgyAcp {
    fn default() -> Self {
        Self::new()
    }
}

/// The files a message names that may go as more than their path: absolute paths of files
/// a user attached (they are kept under an `uploads` directory), of a kind that goes as a
/// picture, a sound or a link. Each once, in the order named, and no more than the driver
/// takes.
pub fn attached(prompt: &str) -> Vec<String> {
    shared::attached(prompt)
}

/// The order of one turn: the message as it is, and with the Host's head before it, for an
/// Antigravity that takes no addition to its instructions.
pub fn order(spec: &TurnSpec) -> Order {
    let given = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string()
    };
    let prompt = match &spec.takeover {
        Some(Input::Agy { first }) => format!("{first}\n\n{}", spec.prompt),
        _ => spec.prompt.clone(),
    };
    let (headed, append) = match &spec.told {
        Some(told) => {
            let head = told.at_head(&spec.session);
            (told::headed(&head, None, &prompt), head)
        }
        None => (prompt.clone(), String::new()),
    };
    Order {
        session: given(&spec.backend_session),
        cwd: spec.cwd.display().to_string(),
        prompt,
        headed,
        append,
        model: given(&spec.model),
        effort: given(&spec.effort).to_lowercase(),
        // Only the new message's files: a record carried before it names old ones.
        attachments: attached(&told::without_restored(&spec.prompt)),
        silence_ms: 0,
        uuid: takeover::attempt_prompt_uuid(
            &spec.agent_id,
            spec.turn,
            spec.trace_id.as_deref(),
            spec.attempt,
        ),
        bound_profile: None,
        bound_error: None,
    }
}

impl Backend for AgyAcp {
    fn id(&self) -> &'static str {
        ID
    }

    fn conversation_fork_unsupported_reason(&self) -> Option<&'static str> {
        Some("agy-acp does not support session forking")
    }

    /// The `agy` card's binary, login and conversations.
    fn runs_through(&self) -> Option<&'static str> {
        Some("agy")
    }

    fn efforts(&self) -> &'static [&'static str] {
        agy::EFFORTS
    }

    /// The driver gives agy a message the Host writes while the turn runs, says when agy took
    /// it (before anything agy says of it), and names it in the result that answers it. The
    /// turn's output alone tells what was read: a Host that restarts reads it in the spool, and
    /// a message the driver never said it took (it refused it, or died before) runs as a turn
    /// of its own (`Backend::records_reads` is false).
    fn steers(&self) -> crate::Steers {
        crate::Steers::Stdin
    }

    /// Steered messages may carry both words and `/uploads/` attachments (the ACP driver encodes
    /// image/audio/link content blocks on steered `session/prompt` calls, verified on `agy 1.5.25`).
    /// A slash command to agy (`/compact`) still waits for a turn of its own.
    fn steers_message(&self, text: &str) -> bool {
        let text = text.trim();
        !text.is_empty() && !text.starts_with('/')
    }

    fn steers_attachments(&self) -> bool {
        true
    }

    fn launch(&self, spec: &TurnSpec) -> Launch {
        let mut turn_order = order(spec);
        if let Some(own) = &self.own {
            match own.load() {
                Ok(profile) => turn_order.bound_profile = Some(profile),
                Err(why) => turn_order.bound_error = Some(why),
            }
        }
        Launch {
            prompt_as_file: false,
            before_stop: Some(("SIGUSR1", STOP_GRACE_MS)),
            program: "clarp-shim".to_string(),
            args: vec![shared::DRIVER.to_string(), self.program.clone()],
            env: vec![
                (SESSION_ENV.to_string(), spec.session.clone()),
                (MANAGED.to_string(), "1".to_string()),
            ],
            // One line: a turn the Host steers keeps the driver's input open after it, for
            // the messages the user sends while it runs (`Backend::steers`).
            stdin: format!("{}\n", turn_order.to_json()).into_bytes(),
        }
    }

    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
        Box::new(AcpInterpreter::new(turn, name))
    }

    /// A conversation is kept while Antigravity has it and it has not been marked as one
    /// that cannot be continued (a thinking block without a valid signature in it).
    /// A bound agent checks only its own isolated profile store and poisoned marks.
    fn keeps(&self, session: &str) -> bool {
        if let Some(own) = &self.own {
            let poisoned = shared::poisoned_mark(&shared::bound_poisoned_dir(&own.home), session)
                .is_some_and(|mark| mark.exists());
            return !poisoned && crate::past::agy_kept(&own.store(), session);
        }
        let poisoned = shared::poisoned_dir()
            .and_then(|dir| shared::poisoned_mark(&dir, session))
            .is_some_and(|mark| mark.exists());
        !poisoned && crate::past::agy_kept(&shared::here(), session)
    }

    fn once(&self, question: &Question) -> Option<Launch> {
        Some(self.question(question, false))
    }

    fn answered(&self, printed: &str) -> Result<String, String> {
        let answer = question_result(printed)
            .ok_or_else(|| "Antigravity ACP returned no result".to_string())?;
        let text = text_of(&answer["result"]).trim();
        if answer["is_error"] == true {
            return Err(shorten(text, 300));
        }
        if text.is_empty() {
            return Err("Antigravity ACP returned no answer".to_string());
        }
        Ok(text.to_string())
    }

    fn reads(&self, reading: &Reading) -> Option<Apart> {
        let question = Question {
            prompt: format!(
                "{}\n\n{}\n\nReturn only a JSON answer matching this schema: {}",
                reading.instructions, reading.asked, reading.schema
            ),
            model: reading.model.clone(),
            effort: reading.effort.clone(),
        };
        Some(Apart {
            launch: self.question(&question, true),
            files: Vec::new(),
            keeps: agy::KEPT_APART.to_vec(),
        })
    }

    fn own_home(&self) -> Option<OwnHome> {
        Some(agy::OWN_HOME)
    }
}

fn question_result(printed: &str) -> Option<Value> {
    printed
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["type"] == "result")
}

/// The provider's words when an ACP one-off process exits unsuccessfully.
pub fn question_failure(printed: &str) -> Option<String> {
    let result = question_result(printed)?;
    let text = text_of(&result["result"]).trim();
    (result["is_error"] == true && !text.is_empty()).then(|| text.to_string())
}

impl AgyAcp {
    fn question(&self, question: &Question, read_only: bool) -> Launch {
        let order = Order {
            prompt: question.prompt.clone(),
            model: question
                .model
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_string(),
            effort: question
                .effort
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
            ..Order::default()
        };
        let mut args = vec![shared::DRIVER.to_string(), self.program.clone()];
        if read_only {
            args.push(shared::READ_ONLY.to_string());
        }
        Launch {
            prompt_as_file: false,
            before_stop: None,
            program: "clarp-shim".to_string(),
            args,
            // Scratch homes carry the login used for one-off questions, as
            // before. A separate conversation profile belongs to agent turns.
            env: vec![(shared::PROFILE_ENV.to_string(), String::new())],
            stdin: format!("{}\n", order.to_json()).into_bytes(),
        }
    }
}


#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
