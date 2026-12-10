//! How a turn ended, beyond "clean", read off the tool's own words.
//!
//! What the Host does next depends on it. A dropped connection is worth trying again in
//! silence. A usage limit, a sign-in that ran out, a plan that lacks the model: another
//! account may serve the turn, so it waits for one. A stop was meant. Everything else the
//! user is told. A tool says these things in its own words, and they change with every
//! release of every tool, so the reading is a list of wordings, kept in one place.
//!
//! These are the Python Host's readings (`server/lib/error_classify.py`), wording for
//! wording, and they are held to it by every text its own tests use
//! (`tests/failure_vectors.rs`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

pub const CLEAN: &str = "clean";
/// The link between the tool and its provider broke in the middle. Worth a few tries.
pub const CONNECTION: &str = "connection";
/// The provider answered, with back-pressure or an error of its own.
pub const TRANSIENT: &str = "transient";
/// The turn was ended on purpose. Never tried again.
pub const INTERRUPTED: &str = "interrupted";
/// The account is out of usage, quota or credits.
pub const USAGE_LIMIT: &str = "usage_limit";
/// The sign-in ran out or could not be renewed.
pub const AUTH: &str = "auth";
/// The account's plan does not include the model.
pub const ACCOUNT_PLAN: &str = "account_plan";
/// The conversation no longer fits the model: asked again, it fits no better, and no other
/// account has a longer one. A kind of this Host's own: the Python Host reads it as the tool's
/// exit.
pub const PROMPT_TOO_LONG: &str = "prompt_too_long";
/// The tool's process ended badly, without a word that says why.
pub const RUNNER_EXIT: &str = "runner_exit";
pub const TIMEOUT: &str = "timeout";
/// The Host ended the turn before a process ran for it. Never read off a text: the Host
/// names it itself.
pub const NOT_STARTED: &str = "not_started";
pub const UNKNOWN: &str = "unknown";
pub const MUSE_SESSION_LOCKED: &str = "muse_session_locked";
/// The provider turned the request down as malformed: a tool or call id it does not take, an
/// empty tool result, a payload it calls invalid, a plain 400. Asked again in the same session
/// it fails the same way, since the session's history is what it rejects. A kind of this
/// Host's own.
pub const INVALID_REQUEST: &str = "invalid_request";
/// The model refused: a safety filter blocked its answer. A kind of this Host's own.
pub const REFUSED: &str = "refused";
/// The tool's session is held by another process (a Codex thread with another active
/// writer). Worth a try again in a moment. A kind of this Host's own.
pub const SESSION_LOCKED: &str = "session_locked";
/// The tool would have run, or ran, on another model provider than the one its agent is
/// bound to (an agent with a provider of its own, `codex_provider`). Never tried again: the
/// agent's configuration has to be put right first. The Host names it itself, by the words
/// [`provider_mismatch`] begins with; a tool's own words never read as it.
pub const PROVIDER_MISMATCH: &str = "provider_mismatch";

/// Something outside the Host ended the turn's process with a signal (an operator's `kill`, a
/// service manager): not the tool's failure, nor a stop the Host was asked for. Never tried
/// again, and not counted as the tool's failure. The Host names it itself, by the words
/// [`ended_from_outside`] begins with (issue 829).
pub const ENDED_FROM_OUTSIDE: &str = "ended_from_outside";

/// What the words of a turn ended from outside begin with.
const ENDED_FROM_OUTSIDE_MARK: &str = "ended_from_outside:";

/// The words a turn ends with whose process a signal from outside the Host ended: the mark
/// of the kind, then the sentence with the signal.
pub fn ended_from_outside(signal: &str) -> String {
    format!(
        "{ENDED_FROM_OUTSIDE_MARK} The turn's process was ended from outside ({})",
        signal.trim()
    )
}

/// Whether a failure of this kind says nothing more than that the process went: what a tool
/// writes as a signal ends it (an error with no words, a bad exit, an interruption, a pipe or
/// stream that closed under it, a wait that ran out). Only such a failure is told as ended
/// from outside when a signal from outside came first: a kill is not a network to try again.
/// One that is about the account (a usage limit, a sign-in) keeps its kind, so the account
/// switch still happens.
pub fn yields_to_outside(kind: &str) -> bool {
    matches!(
        kind,
        UNKNOWN | RUNNER_EXIT | INTERRUPTED | CLEAN | CONNECTION | TIMEOUT
    )
}

/// The sentence of a turn ended from outside, without its mark. `None` for any other words.
pub fn outside_sentence(said: &str) -> Option<&str> {
    said.trim()
        .strip_prefix(ENDED_FROM_OUTSIDE_MARK)
        .map(str::trim)
}

/// The agent's working folder is not there, or is no folder (a worktree removed after its
/// branch landed): nothing can be started in it. Never tried again: no try brings the folder
/// back. The Host names it itself, by the words [`clarp_spool::folder_gone`] makes; a tool's
/// own words never read as it.
pub const FOLDER_MISSING: &str = "folder_missing";

/// What follows the mark in words of a missing folder: the folder, said as no folder where it
/// is one. `None` for any other words.
pub fn missing_folder(said: &str) -> Option<&str> {
    said.trim()
        .strip_prefix(clarp_spool::FOLDER_MISSING_MARK)
        .map(str::trim)
}

/// What the user is told of a turn that could not start because its agent's folder is gone:
/// which folder, and what to do. `missing`: what [`missing_folder`] found.
pub fn folder_missing_sentence(missing: &str) -> String {
    match missing.strip_prefix(clarp_spool::NOT_A_FOLDER) {
        Some(dir) => format!(
            "This agent's folder {} is not a folder. Recreate it as a folder, or make a new \
             agent in another folder",
            dir.trim()
        ),
        None => format!(
            "This agent's folder {missing} no longer exists. Recreate it, or make a new agent \
             in another folder"
        ),
    }
}

/// Whether a turn that failed of this kind never had its tool started.
pub fn never_started(kind: &str) -> bool {
    kind == NOT_STARTED || kind == FOLDER_MISSING
}

/// What the words of a provider mismatch begin with, so that wherever they are read they are
/// read as that kind.
const PROVIDER_MISMATCH_MARK: &str = "provider_mismatch:";

/// The words a turn ends with whose tool was refused, or stopped, for running on another
/// provider than its agent's: the mark of the kind, then why in plain words.
pub fn provider_mismatch(why: &str) -> String {
    format!("{PROVIDER_MISMATCH_MARK} {}", why.trim())
}

/// The kinds the user is told of, once the Host has stopped trying.
pub const NOTIFY: [&str; 17] = [
    INVALID_REQUEST,
    REFUSED,
    SESSION_LOCKED,
    CONNECTION,
    TRANSIENT,
    INTERRUPTED,
    USAGE_LIMIT,
    AUTH,
    ACCOUNT_PLAN,
    PROMPT_TOO_LONG,
    RUNNER_EXIT,
    TIMEOUT,
    NOT_STARTED,
    MUSE_SESSION_LOCKED,
    PROVIDER_MISMATCH,
    FOLDER_MISSING,
    ENDED_FROM_OUTSIDE,
];

/// The kinds this Host reads that the Python Host does not (`docs/differences.md`).
pub const OWN_KINDS: [&str; 7] = [
    INVALID_REQUEST,
    REFUSED,
    SESSION_LOCKED,
    PROMPT_TOO_LONG,
    PROVIDER_MISMATCH,
    FOLDER_MISSING,
    ENDED_FROM_OUTSIDE,
];

/// The words a turn ends with whose tool said the conversation is too long for its model:
/// the tool's own, after the Host's where they do not say it themselves, so that they are
/// read as that kind whatever the tool's wording.
pub fn prompt_too_long(said: &str) -> String {
    let said = said.trim();
    if PROMPT_TOO_LONG_RE.is_match(said) {
        said.to_string()
    } else if said.is_empty() {
        PROMPT_TOO_LONG_SAID.to_string()
    } else {
        format!("{PROMPT_TOO_LONG_SAID}: {said}")
    }
}

/// How the Host says it, where the tool's words do not.
const PROMPT_TOO_LONG_SAID: &str = "Prompt is too long";

/// What a turn shows while it waits for the machine's network to come back.
pub const NETWORK_WAIT: &str = "Waiting for the network";

/// How the Host says, before the tool's own words, that a turn ended because the machine had
/// no network for as long as a turn waits for it (`recovery::NETWORK_WAIT_MOST_MS`).
const NETWORK_GONE_SAID: &str = "No network for 15 minutes";

/// The words a turn ends with that waited for the network in vain: the Host's, then the
/// tool's, so that both the sentence and what the tool said are kept.
pub fn network_gone(said: &str) -> String {
    let said = said.trim();
    if said.starts_with(NETWORK_GONE_SAID) {
        said.to_string()
    } else if said.is_empty() {
        NETWORK_GONE_SAID.to_string()
    } else {
        format!("{NETWORK_GONE_SAID}: {said}")
    }
}

/// What a Codex turn says when its failure reads like a usage limit and the provider did
/// not confirm that the quota is spent.
pub const QUOTA_UNCONFIRMED_MESSAGE: &str = "Codex could not complete this request. Try again";

// A usage window: the account's allowance is spent until its window resets. Nothing to do
// but wait, or use another account.
const USAGE_WINDOW: &str = r"out of usage|usage (limit|cap|quota|exhausted|exceeded|reached)|session limit|hit your .*limit.*resets";
// Everything else of the kind: credits, billing, payment, a suspended account, a monthly or
// hard limit, a trial, a model that refuses this client. No reset clears these.
const USAGE_OTHER: &str = concat!(
    r"out of credits?|workspace is out of credits?|",
    r"(quota|credits?|(?:usage|credit|account) balance) (exceeded|exhausted|depleted|reached|used up)|",
    r"insufficient (quota|credits?|credit balance)|",
    r"exceeded your current quota|monthly limit|billing hard limit|",
    r"monthly spending limit|monthly included credits|",
    r"free tier can only be used from within opencode|",
    r"payment required|status(?: code)? 402\b|\b402 payment\b|",
    r"resource[_ ]exhausted|no credits? remaining|trial quota|",
    r"credits? balance is too low",
);

fn pattern(source: &str) -> Regex {
    // The wordings are written here, not read from anywhere: one that does not compile is a
    // mistake in this file, which the tests of this module would not get past.
    #[allow(clippy::expect_used)]
    Regex::new(&format!("(?i){source}")).expect("a pattern of this module compiles")
}

static TIMEOUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"turn timed out|watchdog|idle timeout|no output for|timeout waiting for response")
});
static INTERRUPTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"turn[_ ]aborted|deliberately interrupted|user interrupted|",
        r"sigterm|sigint|killed by signal|aborted by user|interrupted the previous|",
        r"operation was aborted",
    ))
});
static CONNECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"socket connection was closed|socket hang ?up|connection closed|",
        r"econnreset|epipe|etimedout|enetunreach|econnrefused|",
        r"getaddrinfo|eai_again|enotfound|",
        r"fetch failed|network (error|timeout)|stream (disconnected|interrupted)|",
        r"connection error|connection reset|premature close|terminated unexpectedly",
    ))
});
static TRANSIENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"overloaded|rate[ _]?limit|too many requests|\b429\b|",
        r"\b5\d{2}\b|internal server error|service unavailable|bad gateway|",
        r"gateway time-?out|api (error|timeout).*(retry|temporar)|temporarily unavailable|",
        r"temporarily limiting|",
        r"upstream request failed|endpoint is unavailable",
    ))
});
static USAGE_LIMIT_RE: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!("{USAGE_WINDOW}|{USAGE_OTHER}")));
// A usage limit named only to be denied: Claude Code 2.1.321 says "(not your usage limit)"
// when its provider's servers hold requests back for a moment.
static DENIED_USAGE_LIMIT_RE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\bnot (?:your |an? |the )?usage (?:limit|cap|quota)"));
static USAGE_WINDOW_RE: LazyLock<Regex> = LazyLock::new(|| pattern(USAGE_WINDOW));
static USAGE_OTHER_RE: LazyLock<Regex> = LazyLock::new(|| pattern(USAGE_OTHER));
static STATES_ITS_RESET_RE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\bresets\b|\breset (?:at|in|on)\b|\bwill reset\b"));
static NO_RESET_CLEARS_RE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\bcredits?\b|payment|suspend|billing|\btrial\b|free tier"));
static AUTH_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"failed to authenticate|oauth session expired|could not be refreshed|",
        r"not logged in|invalid_grant|token (has )?expired|",
        r"\b401\b.*unauthori[sz]ed|unauthori[sz]ed.*\b401\b|",
        r"please run /login|run `?claude login`?|",
        r"insufficient authentication scopes|log back in \(/login\)",
    ))
});
static ACCOUNT_PLAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"model is not supported when using codex with a chatgpt account|",
        r"not (?:available|supported|included) (?:on|in|with|for) your (?:current )?plan|",
        r"your (?:current )?plan does not (?:include|support|have access)",
    ))
});
// A request the provider refused as malformed: "API Error: 400 messages.125.content.1.tool_result:
// content cannot be empty if `is_error` is true" (Claude Code), "Invalid response.create payload:
// Invalid 'input[29].call_id': string too long" (Codex).
static INVALID_REQUEST_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Narrow on purpose: a bare 400 or `invalid_request_error` is also a context that is too
    // long, a sign-in or a plan, and a call id in a tail of tool events says nothing.
    pattern(concat!(
        r"invalid [\w.]+ payload|invalid '?input\[\d+\]|input\[\d+\]\.call_id|",
        r"\bcall_id\b.{0,40}(?:too long|not found|invalid|missing)|no tool (?:call|output) found|",
        r"\btool_use_id\b.{0,60}(?:not found|invalid|unexpected|without|must|does not)|",
        r"\btool_result\b.{0,40}(?:empty|must|cannot|invalid)|messages\.\d+\.content|",
        r"expected a string with maximum length",
    ))
});
// A model's answer blocked by a safety filter.
static REFUSED_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"content safety filters?|blocked by (?:the )?(?:content|safety) (?:filter|polic)|",
        r"prohibited use policy|stop_reason\W{0,4}refusal|",
        r"appears to violate our usage policy|unable to respond to this request",
    ))
});
// A session another process holds: Codex's "thread-store conflict: thread ... already has an
// active writer".
static SESSION_LOCKED_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"already has an active writer|thread-store conflict|session is locked")
});
// Claude Code 2.1.321: "Prompt is too long · the request is ~1050000 tokens (limit 1000000)
// ...", with `terminal_reason` `prompt_too_long` on its result.
static PROMPT_TOO_LONG_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"\bprompt is too long\b|context_length_exceeded|exceeds the context window|maximum context length",
    )
});
static RUNNER_EXIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"\b(codex|clarp|agy|claude|agent|opencode)\s+exited\s+rc=\d+|",
        r"\b(exit status|exited with code)\s+\d+|",
        r"\bprocess exited\b.*\b(rc|code)=?\s*\d+",
    ))
});
static ACCOUNT_WAIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(concat!(
        r"\AWaiting for an? \S+ account (?:with available usage|",
        r"that serves .+?; the active one does not right now)\z",
    ))
    .expect("a pattern of this module compiles")
});
static PROVIDER_MESSAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r#""message"\s*:\s*"((?:[^"\\]|\\.)*)""#).expect("a pattern of this module compiles")
});
static OPENCODE_FREE_RE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"free tier can only be used from within opencode"));
static PROVIDER_DOWN_RE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"upstream request failed|endpoint is unavailable"));
// A provider that turned a request away for a moment, in its own words or by its status.
// Narrower than the transient kind, which also takes any number of the 500s in a text.
static PROVIDER_BUSY_RE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"overloaded|rate[ _]?limit|too many requests|\b429\b|\b529\b|",
        r"temporarily (?:limiting|unavailable)|service unavailable|bad gateway|",
        r"gateway time-?out|internal server error|api error:? 5\d\d\b",
    ))
});

/// What a tool said, without what it says a failure is not: a denial is no reading of it.
fn affirmed(message: &str) -> std::borrow::Cow<'_, str> {
    DENIED_USAGE_LIMIT_RE.replace_all(message, " ")
}

/// Whether a failure's words say that its provider turned the request away for a moment:
/// overloaded, holding requests back, or answering with a status of its own that passes.
/// Only such a transient failure is worth waiting for and trying again.
pub fn provider_busy(message: &str) -> bool {
    PROVIDER_BUSY_RE.is_match(message)
}

/// The kind of a failure, from what a tool said of it.
pub fn classify_error(message: &str) -> &'static str {
    let text = message.trim();
    if text.is_empty() {
        return UNKNOWN;
    }
    if text.starts_with("muse_session_locked:") {
        return MUSE_SESSION_LOCKED;
    }
    if text.starts_with(PROVIDER_MISMATCH_MARK) {
        return PROVIDER_MISMATCH;
    }
    if text.starts_with(clarp_spool::FOLDER_MISSING_MARK) {
        return FOLDER_MISSING;
    }
    if text.starts_with(ENDED_FROM_OUTSIDE_MARK) {
        return ENDED_FROM_OUTSIDE;
    }
    let text = affirmed(text);
    // The order is the reading. A watchdog's kill is a signal too, and is a timeout, not a
    // stop. A turn that was stopped often also prints a broken pipe as it goes, and must
    // not be tried again. A prompt that is too long counts its tokens, and a count can read
    // as a server's error (`1,529,000`); the tool exits badly on it as well. A usage limit
    // that advertises a plan is a usage limit.
    // A refusal is the model's answer, which a bad exit after it does not change. A malformed
    // request names its status (400) and its indexes, which read as nothing else once the
    // account's kinds are ruled out; a session another process holds says so before its exit.
    let order: [(&LazyLock<Regex>, &str); 12] = [
        (&TIMEOUT_RE, TIMEOUT),
        (&INTERRUPTED_RE, INTERRUPTED),
        (&PROMPT_TOO_LONG_RE, PROMPT_TOO_LONG),
        (&REFUSED_RE, REFUSED),
        (&USAGE_LIMIT_RE, USAGE_LIMIT),
        (&ACCOUNT_PLAN_RE, ACCOUNT_PLAN),
        (&AUTH_RE, AUTH),
        (&SESSION_LOCKED_RE, SESSION_LOCKED),
        (&INVALID_REQUEST_RE, INVALID_REQUEST),
        (&CONNECTION_RE, CONNECTION),
        (&TRANSIENT_RE, TRANSIENT),
        (&RUNNER_EXIT_RE, RUNNER_EXIT),
    ];
    order
        .iter()
        .find(|(wording, _)| wording.is_match(&text))
        .map_or(UNKNOWN, |(_, kind)| *kind)
}

/// Whether a failure is a usage window that clears at its reset: something to wait for.
/// True only for a text that reads as a spent window and as nothing else of the kind: one
/// that also names credits, billing or payment is not known to clear by waiting. A text
/// of the kind that states its own reset is a window, unless it names something no reset
/// clears.
pub fn usage_limit_resets(message: &str) -> bool {
    let message = affirmed(message);
    let message = message.as_ref();
    if STATES_ITS_RESET_RE.is_match(message) && USAGE_LIMIT_RE.is_match(message) {
        return !NO_RESET_CLEARS_RE.is_match(message);
    }
    USAGE_WINDOW_RE.is_match(message) && !USAGE_OTHER_RE.is_match(message)
}

/// A plain reason for a refusal whose own words do not tell the user what to do. Empty
/// when the words of its kind will do.
pub fn explain(message: &str) -> &'static str {
    if OPENCODE_FREE_RE.is_match(message) {
        "This free OpenCode model only runs in OpenCode's own apps. Choose another model for this agent"
    } else if message.trim_start().starts_with(NETWORK_GONE_SAID) {
        "This computer had no network for 15 minutes, so the turn stopped. Send it again once \
         it is online"
    } else if PROVIDER_DOWN_RE.is_match(message) {
        "This model's provider is unavailable right now. Try again later or choose another model"
    } else {
        ""
    }
}

/// A failure as a person should read it: a provider's JSON body, which a tool appends to
/// its own words, gives way to the message inside it. Anything else comes back as it was,
/// without what is around it.
pub fn provider_message(message: &str) -> String {
    let text = message.trim();
    let Some(start) = text.find('{') else {
        return text.to_string();
    };
    let Some(last) = PROVIDER_MESSAGE_RE
        .captures_iter(&text[start..])
        .last()
        .and_then(|found| found.get(1))
    else {
        return text.to_string();
    };
    let Ok(inner) = serde_json::from_str::<String>(&format!("\"{}\"", last.as_str())) else {
        return text.to_string();
    };
    let prefix = text[..start].trim();
    if prefix.is_empty() {
        inner
    } else {
        format!("{prefix} {inner}").trim().to_string()
    }
}

/// Whether a value counts as said, the way the Python Host's tools count it: nothing,
/// zero, an empty text and an empty list do not.
fn says(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(truth) => *truth,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// The kind of a turn's end, from the tool's own last word on it (Claude's `result`).
/// A result that says it failed and gives no words anyone knows is told as `transient`:
/// better told than silent.
pub fn classify_result(event: &Value) -> &'static str {
    let Some(fields) = event.as_object() else {
        return CLEAN;
    };
    let written = |key: &str| match fields.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(value) if says(value) => value.to_string(),
        _ => String::new(),
    };
    let subtype = written("subtype");
    let failed =
        fields.get("is_error").is_some_and(says) || subtype.to_lowercase().contains("error");
    if !failed {
        return CLEAN;
    }
    let text = ["result", "error", "message", "subtype"]
        .map(written)
        .join(" ");
    match classify_error(&text) {
        UNKNOWN => TRANSIENT,
        kind => kind,
    }
}

/// What a turn shows while it waits for an account. An empty model: no account has usage.
/// A model, or none named: the active account does not serve it right now, while the rest
/// of the pool works.
pub fn account_wait_message(backend: &str, model: Option<&str>) -> String {
    match model {
        Some("") => format!("Waiting for a {backend} account with available usage"),
        model => format!(
            "Waiting for a {backend} account that serves {}; the active one does not right now",
            model.unwrap_or("this model")
        ),
    }
}

/// Whether a failure's text is, whole, a turn's wait for an account.
pub fn is_account_wait_message(text: &str) -> bool {
    ACCOUNT_WAIT_RE.is_match(text)
}

/// What the user is shown of a turn that ended on a failure: in the agent's state, and as a
/// row under the message that caused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    /// The sentence: what explains the tool's words when something does, else the kind's own.
    pub message: String,
    /// What the tool said, cut to 200 characters.
    pub error: String,
    /// The provider's own words out of it, cut to 500.
    pub provider_message: String,
    /// The sentence, and that the message is kept.
    pub summary: String,
    /// The row in the conversation: the sentence, and below it the provider's words when the
    /// sentence does not hold them already.
    pub row: String,
}

/// What only some callers know of a failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Known {
    /// Whether the provider confirmed that the quota is spent. `Some(false)`: it was asked
    /// and did not.
    pub quota_confirmed: Option<bool>,
    /// The account was switched already, and the switch waits for the tool's other agents.
    pub switch_pending: bool,
    /// When the account that ran out has usage again, where the tool said so.
    pub resets: Option<Resets>,
}

/// When an account that ran out has usage again, and when that was said: what the time is
/// told against. A time on the day it was said is told as a time of day, and one on another
/// day with its day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resets {
    pub at_ms: i64,
    pub said_at_ms: i64,
}

/// The text, and after it when the account has usage again, in the Host's own time: "Usage
/// limit reached · resets 18:27". The text alone where no reset is known.
pub fn with_reset(text: &str, resets: Option<Resets>) -> String {
    // The zone is looked up only for a reset: this is asked for every agent's state.
    match resets.and_then(|resets| reset_time_in(resets, &jiff::tz::TimeZone::system())) {
        Some(time) => format!("{text} · resets {time}"),
        None => text.to_string(),
    }
}

/// The time an account has usage again, in this zone: "18:27" on the day it was said,
/// "Wed 18:27" within the week after, "30 Nov 18:27" beyond, and "2 Jan 2027 18:27" in
/// another year. `None` for a time that is no time.
pub fn reset_time_in(resets: Resets, zone: &jiff::tz::TimeZone) -> Option<String> {
    let zoned = |ms: i64| {
        jiff::Timestamp::from_millisecond(ms)
            .ok()
            .map(|at| at.to_zoned(zone.clone()))
    };
    let (at, said) = (zoned(resets.at_ms)?, zoned(resets.said_at_ms)?);
    let clock = at.strftime("%H:%M").to_string();
    let ahead = said.date().until(at.date()).ok()?.get_days();
    Some(match ahead {
        0 => clock,
        1..=6 => format!("{} {clock}", at.strftime("%a")),
        _ if at.year() == said.year() => format!("{} {} {clock}", at.day(), at.strftime("%b")),
        _ => format!("{} {} {} {clock}", at.day(), at.strftime("%b"), at.year()),
    })
}

/// The sentence of a kind of failure whose words explain nothing by themselves.
fn sentence(kind: &str, model: &str) -> String {
    match kind {
        CONNECTION => "Connection lost — retries exhausted".to_string(),
        TRANSIENT => "API unavailable (overloaded / rate limited)".to_string(),
        INTERRUPTED => "Turn interrupted".to_string(),
        crate::agent_moves::MOVED => "The agent moved to another Host".to_string(),
        USAGE_LIMIT => "Usage limit reached".to_string(),
        INVALID_REQUEST => "The provider rejected the conversation's history. Start a fresh \
             session and try again"
            .to_string(),
        REFUSED => "The model refused to answer (a safety filter blocked it)".to_string(),
        SESSION_LOCKED => {
            "The tool's session is busy in another process. Try again in a moment".to_string()
        }
        AUTH => "Sign-in expired — could not refresh the account".to_string(),
        RUNNER_EXIT => "Agent process exited unexpectedly".to_string(),
        TIMEOUT => "Turn timed out — backend stopped responding".to_string(),
        NOT_STARTED => "The turn could not be started".to_string(),
        FOLDER_MISSING => "The turn could not start: the agent's folder no longer exists. \
             Recreate it, or make a new agent in another folder"
            .to_string(),
        PROVIDER_MISMATCH => "This agent's turn was stopped: it ran, or would have run, on \
             another model provider than the one it is bound to. Check its Codex home and provider"
            .to_string(),
        PROMPT_TOO_LONG => "This conversation is too long for the model. Compact it or start \
             a new one"
            .to_string(),
        ACCOUNT_PLAN => format!(
            "This account's plan does not include {}. Switch to an account that has it or \
             choose another model",
            if model.is_empty() {
                "this model"
            } else {
                model
            }
        ),
        _ => "Turn failed".to_string(),
    }
}

/// What the user is told of a turn of this model that ended on a failure of this kind, with
/// these words of the tool's. The Python Host's wording (`turn_retry._mark_interrupted` and
/// `_record_failure_row`), held to it by `tests/failure_vectors.rs`.
pub fn told(kind: &str, said: &str, model: &str, known: Known) -> Told {
    // A missing folder is said in the Host's own sentence, which names the folder: there are
    // no words of a tool's to add.
    if let Some(dir) = missing_folder(said) {
        let message = folder_missing_sentence(dir);
        return Told {
            summary: format!("{message}. Your message is saved."),
            error: said.chars().take(200).collect(),
            provider_message: String::new(),
            row: format!("{message}."),
            message,
        };
    }
    // So is a turn ended from outside: the Host's sentence names the signal, and the tool's
    // words, written as it was ended, say nothing of it.
    if let Some(sentence) = outside_sentence(said) {
        let message = sentence.to_string();
        return Told {
            summary: format!("{message}. Your message is saved."),
            error: said.chars().take(200).collect(),
            provider_message: String::new(),
            row: format!("{message}."),
            message,
        };
    }
    let explained = explain(said);
    let mut message = if explained.is_empty() {
        sentence(kind, model)
    } else {
        explained.to_string()
    };
    if kind == USAGE_LIMIT && known.quota_confirmed == Some(false) {
        message = QUOTA_UNCONFIRMED_MESSAGE.to_string();
    } else if kind == USAGE_LIMIT && explained.is_empty() {
        message = with_reset(&message, known.resets);
    }
    if known.switch_pending {
        message.push_str(
            " — the account switch waits until no Codex agent is busy; send again once they finish",
        );
    }
    let provider = provider_message(said);
    let mut row = format!("{message}.");
    if !provider.is_empty() && !message.contains(provider.as_str()) {
        row.push_str("\n\n");
        row.extend(provider.chars().take(1000));
    }
    Told {
        summary: format!("{message}. Your message is saved."),
        error: said.chars().take(200).collect(),
        provider_message: provider.chars().take(500).collect(),
        message,
        row,
    }
}

mod cli;
pub use cli::*;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
