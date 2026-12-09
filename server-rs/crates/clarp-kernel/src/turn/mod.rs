//! A turn: the work an agent does for one message, as a state machine.
//!
//! There are two ways to move a turn, and they cannot disagree because one is built on the other.
//!
//! - The actor *decides* with the typed transitions (`Queued::start`, `Running::complete`, ...).
//!   Each consumes the state it leaves, so a transition that makes no sense is not written wrongly,
//!   it does not compile: a settled turn has no `complete`, a queued turn has no `stop`.
//! - A restart *replays* events read from the log with [`Turn::apply`]. Events on disk are data,
//!   so there the check happens when it runs, and a sequence that makes no sense is a corrupt log.
//!
//! Every typed transition returns the event that records it; applying that event to the old state
//! gives the same new state. The tests hold the two to that.

use serde::{Deserialize, Serialize};

/// A turn's number within its agent. The first turn is 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TurnId(pub u64);

/// Who asked for the turn. Admission decides differently for each.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "kebab-case")]
pub enum Origin {
    #[default]
    User,
    Agent {
        agent_id: String,
    },
    /// Something the Host does by itself, by the name the apps file it under: `automation`
    /// for a goal that is taken up again, a schedule, an answer that is delivered.
    Trigger {
        name: String,
    },
    /// The Host has reserved a turn for Codex to continue its native goal.
    NativeGoal,
}

impl Origin {
    pub fn is_user(&self) -> bool {
        *self == Self::User
    }

    /// A fresh instruction from the user, including one carried by the Oracle.
    pub fn is_user_send(&self) -> bool {
        self.is_user() || matches!(self, Self::Trigger { name } if name == "oracle")
    }

    /// The word the contract has for it.
    pub fn name(&self) -> &str {
        match self {
            Self::User => "user",
            Self::Agent { .. } => "agent",
            Self::Trigger { name } => name,
            Self::NativeGoal => "codex-goal",
        }
    }

    /// What kind of automated activity a turn is that began this way: an event of a watcher
    /// outside, or the Host's own routine. The apps fold such turns away. Empty: none.
    pub fn automation_kind(&self) -> &str {
        automation_kind(self.name())
    }
}

/// What a turn is filed under in which a tool makes its own conversation shorter, asked for
/// from an app: nobody's message, and nothing is said in it. The Python Host has no such
/// turn (it types into the tool's own screen), so the word is this Host's.
pub const COMPACTION: &str = "compaction";

/// What the turn is filed under in which an agent that is about to move to another tool
/// summarizes the part of its conversation that does not fit, on its old tool: nobody's
/// message, and what it answers is carried at the head of the new tool's session, not as a
/// turn of the conversation.
pub const TRANSIT_SUMMARY: &str = "transit-summary";

/// [`Origin::automation_kind`] for an origin by its name.
pub fn automation_kind(origin: &str) -> &str {
    match origin {
        "watcher" | "heartbeat" | "leader_tick" | "janitor" | COMPACTION => origin,
        _ => "",
    }
}

/// What a chat files the prompt a goal's owner is woken with under: the Host's own business,
/// as a heartbeat's prompt is, never a message the user typed (the owner, 23 Nov 2026: it
/// "should not appear in chat"). What the agent answers in that turn is shown as ever.
pub const GOAL_WAKE: &str = "goal";

/// The automation kind of a message by its origin and its id: a goal's wake, which the Host
/// files under origin `automation` with the id `u-` and the wake's own id (before this rule
/// too, and on the other Host), is [`GOAL_WAKE`]; any other message is its origin's
/// ([`automation_kind`]). A person's message is never a wake, whatever id it was sent under.
pub fn message_automation_kind<'a>(origin: &'a str, id: &str) -> &'a str {
    let wake = origin == "automation"
        && id
            .strip_prefix("u-")
            .is_some_and(|rest| rest.starts_with(crate::goals::WAKE_PREFIX));
    if wake {
        GOAL_WAKE
    } else {
        automation_kind(origin)
    }
}

/// Whether this id (a row's, or a queue item's, which comes without `u-`) is one a goal's wake
/// is filed under. The id alone does not make a message a wake: [`message_automation_kind`]
/// asks for origin `automation` too. This says only where a wake may stand.
pub fn names_a_goal_wake(queue_id: &str) -> bool {
    let id = queue_id.strip_prefix("u-").unwrap_or(queue_id);
    id.starts_with(crate::goals::WAKE_PREFIX)
}

/// What the Host files the note under that asks an agent to take up again a turn the owner's
/// message cut short (issue 839): the Host's own business, never a message the user typed.
pub const MADE_WAY: &str = "made-way";

/// Whether the turns of an origin are left out of a chat that is read without automation.
/// A janitor's are automated and stay: it works in a chat of its own.
pub fn left_out_of_chats(origin: &str) -> bool {
    matches!(
        origin,
        "watcher" | "heartbeat" | "leader_tick" | COMPACTION | MADE_WAY
    )
}

/// Whether a turn of this origin that fails is told in the agent's state alone, with no row in
/// the conversation: nobody was waiting for it (the Python Host's `SILENT_ORIGINS`).
pub fn silent_when_failed(origin: &str) -> bool {
    matches!(
        origin,
        "heartbeat" | "leader_tick" | "janitor" | "watcher" | MADE_WAY
    )
}

/// How a message enters the mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Admission {
    /// Said to the agent: the agent comes to it when it is free. A hold that was placed before
    /// it came does not hold it: someone said this after the stop, and means it. Like every
    /// message, it enters the conversation when its turn starts; while it waits it keeps its
    /// delivery receipt, and it can be reworded or taken back in the queue.
    #[default]
    Queue,
    /// The user wants it now: it ends the live turn, goes ahead of what waits its turn, and runs
    /// even while the agent is paused, without lifting the pause.
    Direct,
    /// Left for later by someone: it waits its turn like a message that was said, in the queue,
    /// where it can be taken back, and goes through the queue even when nothing is in its way.
    Later,
    /// Work nobody sits waiting for: it waits in the queue like `Later`, and a hold holds it
    /// like everything that waited when the hold was placed.
    Background,
}

impl Admission {
    fn is_queue(&self) -> bool {
        *self == Self::Queue
    }

    /// Whether a message admitted this way was left for later: it goes through the queue even
    /// when nothing is in its way.
    pub fn left_for_later(self) -> bool {
        matches!(self, Self::Later | Self::Background)
    }
}

/// What a running turn is doing right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Written", into = "Written")]
pub enum Activity {
    Thinking,
    /// Writing its answer.
    Responding,
    Tool {
        name: String,
    },
    /// Waiting for something outside the turn: an approval, a background task.
    Waiting,
    Compacting,
    /// The provider would not answer, and the tool waits to ask it again by itself. To the
    /// apps it is thinking, with words that say why it takes so long.
    Retrying(ProviderRetry),
}

/// One more try of the tool's at a provider that would not answer: which try it is, of how
/// many, and why, in the tool's word and as the provider's status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRetry {
    pub attempt: u32,
    /// The most tries the tool makes before it gives up. 0: it did not say.
    #[serde(default)]
    pub of: u32,
    /// What the tool calls the refusal: `overloaded`, `rate_limit`, `server_error`, ...
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// The provider's HTTP status, where the tool gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl ProviderRetry {
    /// The words the apps show while it waits: "API overloaded, retrying 2/10".
    pub fn headline(&self) -> String {
        let why = match (self.error.as_str(), self.status) {
            ("overloaded", _) => "API overloaded".to_string(),
            ("rate_limit", _) => "API rate limited".to_string(),
            ("server_error", _) => "An API error".to_string(),
            (_, Some(status)) => format!("API error {status}"),
            _ => "An API error".to_string(),
        };
        match self.of {
            0 => format!("{why}, retrying ({})", self.attempt),
            of => format!("{why}, retrying {}/{of}", self.attempt),
        }
    }
}

/// An activity as the log keeps it. A retry is written as thinking with the retry beside it:
/// a build of the Host from before retries were kept reads such a line as thinking, which is
/// what it was to the apps, so the log stays readable to it after a rollback.
#[derive(Serialize, Deserialize)]
#[serde(tag = "activity", rename_all = "kebab-case")]
enum Written {
    Thinking {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry: Option<ProviderRetry>,
    },
    Responding,
    Tool {
        name: String,
    },
    Waiting,
    Compacting,
}

impl From<Written> for Activity {
    fn from(written: Written) -> Self {
        match written {
            Written::Thinking { retry: None } => Self::Thinking,
            Written::Thinking { retry: Some(retry) } => Self::Retrying(retry),
            Written::Responding => Self::Responding,
            Written::Tool { name } => Self::Tool { name },
            Written::Waiting => Self::Waiting,
            Written::Compacting => Self::Compacting,
        }
    }
}

impl From<Activity> for Written {
    fn from(activity: Activity) -> Self {
        match activity {
            Activity::Thinking => Self::Thinking { retry: None },
            Activity::Retrying(retry) => Self::Thinking { retry: Some(retry) },
            Activity::Responding => Self::Responding,
            Activity::Tool { name } => Self::Tool { name },
            Activity::Waiting => Self::Waiting,
            Activity::Compacting => Self::Compacting,
        }
    }
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
pub enum Outcome {
    Completed,
    Failed {
        reason: String,
        /// What kind of failure it was (`failures`), as it was read when it happened: what
        /// the user is told follows from it, and the wordings it is read from change. Empty
        /// in a log that was written before the kind was kept.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        kind: String,
    },
    /// Someone stopped it: who, whether the Host knew it was they, and why. The last two are
    /// absent from a log written before they were kept, and from a Stop that is the user's own
    /// claim and gave no reason: such a line is written as it was before.
    Stopped {
        by: String,
        #[serde(default, skip_serializing_if = "is_false")]
        verified: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
    },
    /// The tool process went away under the turn: a crash, a killed shim, a lost machine.
    Interrupted {
        reason: String,
    },
    /// A quiet turn superseded by the next user's message. Its receipt is still handed over.
    Replaced {
        by: TurnId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace: Option<String>,
    },
    /// Taken back before it started.
    Withdrawn {
        by: String,
    },
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

impl Outcome {
    /// A turn someone stopped: who, and why.
    pub fn stopped(by: crate::control::Control) -> Self {
        Self::Stopped {
            by: by.actor,
            verified: by.verified,
            reason: by.reason,
        }
    }

    /// Who stopped the turn and why, where someone did.
    pub fn stopped_by(&self) -> Option<crate::control::Control> {
        match self {
            Self::Stopped {
                by,
                verified,
                reason,
            } => Some(crate::control::Control {
                actor: by.clone(),
                verified: *verified,
                reason: reason.clone(),
            }),
            _ => None,
        }
    }

    /// A turn whose tool failed, with the tool's words for it.
    pub fn failed(reason: String) -> Self {
        Self::Failed {
            kind: crate::failures::classify_error(&reason).to_string(),
            reason,
        }
    }

    /// A turn whose tool could not be started. One the Host refused for its provider, or
    /// whose agent's folder is gone, keeps that kind: it is not tried again as a launch that
    /// failed would be.
    pub fn not_started(reason: String) -> Self {
        let kind = match crate::failures::classify_error(&reason) {
            crate::failures::PROVIDER_MISMATCH => crate::failures::PROVIDER_MISMATCH,
            crate::failures::FOLDER_MISSING => crate::failures::FOLDER_MISSING,
            _ => crate::failures::NOT_STARTED,
        };
        Self::Failed {
            kind: kind.to_string(),
            reason,
        }
    }
}

/// Everything that can happen to a turn. These are what the agent's log holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum TurnEvent {
    /// The message was accepted. From here on it is never lost and never runs twice.
    Accepted {
        turn: TurnId,
        message_seq: u64,
        origin: Origin,
        #[serde(default, skip_serializing_if = "Admission::is_queue")]
        admission: Admission,
        at_ms: i64,
        /// The message is another agent addressing this one (coordination between agents): the
        /// sender's agent id, empty for an agent of a peer Host. Absent: the user's, as every
        /// acceptance written before the mark was kept reads. Decided once, at the send, and
        /// written in the same item as the acceptance, which is then found by its key
        /// (`c-<turn>`): no restart falls between the two, and nothing loosens it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coordination: Option<String>,
        /// Absent on older journals, whose original placement still replays.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_word: Option<bool>,
    },
    Started {
        at_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        takeover: Option<crate::takeover::Start>,
    },
    /// The tool told us which of its own sessions carries this turn.
    Bound {
        backend_session: String,
    },
    Moved {
        activity: Activity,
        at_ms: i64,
    },
    /// An attempt ended on a failure that does not end the turn: the turn waits for the next
    /// attempt. `kind` and `reason` are that failure, as it was read then and in the tool's words.
    Parked {
        wait: Wait,
        kind: String,
        reason: String,
        at_ms: i64,
    },
    /// The wait is over: the tool process of the next attempt is being started.
    /// `network_back`: the turn waited for the network, which was gone, and it is back
    /// (absent in what an older Host wrote, and where it is not so).
    Retried {
        at_ms: i64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        network_back: bool,
    },
    Settled {
        outcome: Outcome,
        at_ms: i64,
    },
}

/// What a turn waits for between two attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WrittenWait", into = "WrittenWait")]
pub enum Wait {
    /// A moment, and then the same again: the attempt failed in a way that passes (a
    /// connection that dropped, a tool that stalled, a provider that turned it away for a
    /// moment). The next begins at `until_ms`. `resume`: the turn had begun its work, so the
    /// next attempt tells the tool that the turn is taken up again, and does not give it the
    /// message anew (absent in what an older Host wrote: it gave the message anew).
    Retry {
        until_ms: i64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume: bool,
    },
    /// An account that serves the turn: the attempt failed on its account (a limit that was
    /// reached, a sign-in that ran out). The turn is tried when the tool's login has changed,
    /// and at `until_ms` at the latest, on whatever account is there then. `resets_at_ms`:
    /// when the tool said the account it ran out on has usage again, where it said so. Absent
    /// in a log written before it was kept.
    Account {
        until_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at_ms: Option<i64>,
    },
    /// The machine's network: the attempt failed on its connection to the provider. The Host
    /// checks whether it reaches the provider at all, and every few seconds while it does
    /// not; once it does, the turn is tried again. `until_ms`: when the turn ends if the
    /// network has not come back by then. `resume` as for [`Wait::Retry`].
    Network { until_ms: i64, resume: bool },
}

/// A wait as the log keeps it. A wait for the network is written as a retry at its end with
/// `network` beside it: a build of the Host from before the network wait reads such a line as
/// a retry, waits until then and tries the turn once more, so its log stays readable to it
/// after a rollback.
#[derive(Serialize, Deserialize)]
#[serde(tag = "for", rename_all = "kebab-case")]
enum WrittenWait {
    Retry {
        until_ms: i64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        network: bool,
    },
    Account {
        until_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at_ms: Option<i64>,
    },
}

impl From<WrittenWait> for Wait {
    fn from(written: WrittenWait) -> Self {
        match written {
            WrittenWait::Retry {
                until_ms,
                resume,
                network: false,
            } => Self::Retry { until_ms, resume },
            WrittenWait::Retry {
                until_ms,
                resume,
                network: true,
            } => Self::Network { until_ms, resume },
            WrittenWait::Account {
                until_ms,
                resets_at_ms,
            } => Self::Account {
                until_ms,
                resets_at_ms,
            },
        }
    }
}

impl From<Wait> for WrittenWait {
    fn from(wait: Wait) -> Self {
        match wait {
            Wait::Retry { until_ms, resume } => Self::Retry {
                until_ms,
                resume,
                network: false,
            },
            Wait::Network { until_ms, resume } => Self::Retry {
                until_ms,
                resume,
                network: true,
            },
            Wait::Account {
                until_ms,
                resets_at_ms,
            } => Self::Account {
                until_ms,
                resets_at_ms,
            },
        }
    }
}

impl Wait {
    /// A wait for an account whose reset nobody named.
    pub fn account(until_ms: i64) -> Self {
        Self::Account {
            until_ms,
            resets_at_ms: None,
        }
    }

    /// When the wait is over at the latest.
    pub fn until_ms(&self) -> i64 {
        match self {
            Self::Retry { until_ms, .. }
            | Self::Account { until_ms, .. }
            | Self::Network { until_ms, .. } => *until_ms,
        }
    }

    pub fn is_for_an_account(&self) -> bool {
        matches!(self, Self::Account { .. })
    }

    pub fn is_for_the_network(&self) -> bool {
        matches!(self, Self::Network { .. })
    }

    /// The turn had begun its work: the next attempt goes on from where it stands.
    pub fn resumes(&self) -> bool {
        matches!(
            self,
            Self::Retry { resume: true, .. } | Self::Network { resume: true, .. }
        )
    }

    /// When the account the turn waits on has usage again, where the tool said so.
    pub fn resets_at_ms(&self) -> Option<i64> {
        match self {
            Self::Account { resets_at_ms, .. } => *resets_at_ms,
            Self::Retry { .. } | Self::Network { .. } => None,
        }
    }
}

/// What a turn's waits for an account have been so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccountWaits {
    /// How many of the turn's waits were for an account.
    pub count: u32,
    /// Since when the turn has waited for one, when it has: the time that bounds them all.
    pub since_ms: Option<i64>,
}


mod state;
#[cfg(test)]
mod tests;

pub use state::{
    IllegalTransition, Parked, Queued, RunOutcome, Running, Settled, StartOutcome, Starting, Turn,
};
