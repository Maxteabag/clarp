use serde::{Deserialize, Serialize};

use super::{AccountWaits, Activity, Admission, Origin, Outcome, TurnEvent, TurnId, Wait};

/// A turn that was accepted and waits in the agent's mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub id: TurnId,
    /// The position in the agent's log of the message this turn answers.
    pub message_seq: u64,
    pub origin: Origin,
    pub admission: Admission,
    pub accepted_at_ms: i64,
    pub user_word: bool,
    /// A held unsent continuation resumes on a fresh attempt, keeping its existing row.
    pub attempt: u32,
    /// How many turns took this message into their prompt and gave it back, one after the
    /// other, without their tool having done anything for it (`Agent::give_back`). Rebuilt
    /// from the agent's log like the rest of its state, so a restart keeps it.
    pub given_back: u32,
}

/// A turn whose tool process is being started: for the first time, or again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Starting {
    pub id: TurnId,
    pub message_seq: u64,
    pub origin: Origin,
    pub accepted_at_ms: i64,
    /// When the turn began: its first attempt. A turn is counted from there however often
    /// it is tried.
    pub started_at_ms: i64,
    /// Which attempt this is, from 1.
    pub attempt: u32,
    /// What the attempts before left: the tool's session, and how many tools ran.
    pub backend_session: Option<String>,
    pub tool_count: u32,
    pub account: AccountWaits,
    /// How many of the turn's attempts followed a wait in which the network was gone.
    pub offline: u32,
    /// The turn waited for an account before this attempt: the tool is told that it is
    /// taken up again, not given the message as if for the first time.
    pub recovering: bool,
    /// The attempt before had begun the turn's work when its provider turned it away: the
    /// tool is told that the turn is taken up again, not given the message anew.
    pub resuming: bool,
    /// An earlier attempt reached its tool.
    pub ran_before: bool,
    /// When the turn last changed: its start, or when this attempt began after a wait.
    pub moved_at_ms: i64,
}

/// A turn whose tool process is working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub id: TurnId,
    pub message_seq: u64,
    pub origin: Origin,
    pub accepted_at_ms: i64,
    pub started_at_ms: i64,
    pub attempt: u32,
    pub backend_session: Option<String>,
    pub activity: Activity,
    /// When the tool last said what it is doing (its last move): the time of its activity.
    pub moved_at_ms: i64,
    pub tool_count: u32,
    pub account: AccountWaits,
    pub offline: u32,
    pub ran_before: bool,
}

/// A turn between two attempts. It holds the agent like a turn that runs, and has no tool
/// process: the last attempt's is gone, the next one's is not started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked {
    pub id: TurnId,
    pub message_seq: u64,
    pub origin: Origin,
    pub accepted_at_ms: i64,
    pub started_at_ms: i64,
    /// How many attempts the turn has had.
    pub attempts: u32,
    pub backend_session: Option<String>,
    pub tool_count: u32,
    pub wait: Wait,
    /// The failure the last attempt ended on: what the turn ends on too, when the wait
    /// does not end well.
    pub kind: String,
    pub reason: String,
    pub since_ms: i64,
    pub ran: bool,
    /// The waits for an account, this one included when it is one.
    pub account: AccountWaits,
    /// How many of the turn's attempts followed a wait in which the network was gone.
    pub offline: u32,
}

/// A turn that is over. Nothing moves it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settled {
    pub id: TurnId,
    pub message_seq: u64,
    pub origin: Origin,
    pub outcome: Outcome,
    pub accepted_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub ended_at_ms: i64,
    pub tool_count: u32,
    /// How many attempts the turn had. None for a turn that was taken back before it started.
    pub attempts: u32,
    /// How many of them followed a wait for an account.
    pub account_waits: u32,
    /// A failed launch ended this turn before any attempt reached its tool.
    pub never_ran: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn {
    Queued(Queued),
    Starting(Starting),
    Running(Running),
    Parked(Parked),
    Settled(Settled),
}

/// An event that cannot follow the state it was applied to: the log is corrupt, or the code that
/// wrote it was wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IllegalTransition {
    pub turn: TurnId,
    pub state: &'static str,
    pub event: &'static str,
}

impl std::fmt::Display for IllegalTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "turn {}: `{}` cannot follow the state `{}`",
            self.turn.0, self.event, self.state
        )
    }
}

impl std::error::Error for IllegalTransition {}

impl Queued {
    pub(crate) fn returning_to_tool(&self) -> bool {
        self.attempt > 1
    }

    /// Accepts a message as a turn. This is where a turn begins.
    pub fn accept(
        turn: TurnId,
        message_seq: u64,
        origin: Origin,
        admission: Admission,
        at_ms: i64,
    ) -> (Self, TurnEvent) {
        let user_word = crate::user_word::is_user_word(origin.name(), "", "");
        let event = TurnEvent::Accepted {
            turn,
            message_seq,
            origin: origin.clone(),
            admission,
            at_ms,
            coordination: None,
            user_word: Some(user_word),
        };
        (
            Self {
                id: turn,
                message_seq,
                origin,
                admission,
                accepted_at_ms: at_ms,
                user_word,
                attempt: 1,
                given_back: 0,
            },
            event,
        )
    }

    pub fn start(self, at_ms: i64) -> (Starting, TurnEvent) {
        let next = Starting {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: at_ms,
            attempt: self.attempt,
            backend_session: None,
            tool_count: 0,
            account: AccountWaits::default(),
            offline: 0,
            recovering: false,
            resuming: false,
            ran_before: false,
            moved_at_ms: at_ms,
        };
        (
            next,
            TurnEvent::Started {
                at_ms,
                takeover: None,
            },
        )
    }

    pub fn withdraw(self, by: String, at_ms: i64) -> (Settled, TurnEvent) {
        let outcome = Outcome::Withdrawn { by };
        let next = Settled {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            outcome: outcome.clone(),
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: None,
            ended_at_ms: at_ms,
            tool_count: 0,
            attempts: 0,
            account_waits: 0,
            never_ran: false,
        };
        (next, TurnEvent::Settled { outcome, at_ms })
    }
}

impl Starting {
    /// The tool process is up and working.
    pub fn running(self, at_ms: i64) -> (Running, TurnEvent) {
        let next = Running {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: self.started_at_ms,
            attempt: self.attempt,
            backend_session: self.backend_session,
            activity: Activity::Thinking,
            moved_at_ms: at_ms,
            tool_count: self.tool_count,
            account: self.account,
            offline: self.offline,
            ran_before: self.ran_before,
        };
        (
            next,
            TurnEvent::Moved {
                activity: Activity::Thinking,
                at_ms,
            },
        )
    }

    /// The tool process could not be started, or the start was stopped.
    pub fn settle(self, outcome: StartOutcome, at_ms: i64) -> (Settled, TurnEvent) {
        let outcome = outcome.into_outcome();
        (
            self.ended(outcome.clone(), at_ms),
            TurnEvent::Settled { outcome, at_ms },
        )
    }

    /// The turn as it is once it has ended this way.
    fn ended(self, outcome: Outcome, at_ms: i64) -> Settled {
        Settled {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            never_ran: !self.ran_before && launch_failure(&outcome),
            outcome,
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: Some(self.started_at_ms),
            ended_at_ms: at_ms,
            tool_count: self.tool_count,
            attempts: self.attempt,
            account_waits: self.account.count,
        }
    }
}

/// The ways a turn can end before its tool process was working. It cannot complete from there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    Failed { reason: String },
    Stopped { by: String },
    Interrupted { reason: String },
}

impl StartOutcome {
    fn into_outcome(self) -> Outcome {
        match self {
            Self::Failed { reason } => Outcome::not_started(reason),
            Self::Stopped { by } => Outcome::stopped(crate::control::Control::by(by)),
            Self::Interrupted { reason } => Outcome::Interrupted { reason },
        }
    }
}

/// The ways a running turn can end. It cannot be withdrawn any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Completed,
    Failed { reason: String },
    Stopped { by: String },
    Interrupted { reason: String },
}

impl RunOutcome {
    fn into_outcome(self) -> Outcome {
        match self {
            Self::Completed => Outcome::Completed,
            Self::Failed { reason } => Outcome::failed(reason),
            Self::Stopped { by } => Outcome::stopped(crate::control::Control::by(by)),
            Self::Interrupted { reason } => Outcome::Interrupted { reason },
        }
    }
}

impl Running {
    pub fn bind(mut self, backend_session: String) -> (Self, TurnEvent) {
        self.backend_session = Some(backend_session.clone());
        (self, TurnEvent::Bound { backend_session })
    }

    pub fn moved(mut self, activity: Activity, at_ms: i64) -> (Self, TurnEvent) {
        if matches!(activity, Activity::Tool { .. }) {
            self.tool_count = self.tool_count.saturating_add(1);
        }
        self.activity = activity.clone();
        self.moved_at_ms = at_ms;
        (self, TurnEvent::Moved { activity, at_ms })
    }

    pub fn settle(self, outcome: RunOutcome, at_ms: i64) -> (Settled, TurnEvent) {
        let outcome = outcome.into_outcome();
        (
            self.ended(outcome.clone(), at_ms),
            TurnEvent::Settled { outcome, at_ms },
        )
    }

    /// The turn as it is once it has ended this way.
    fn ended(self, outcome: Outcome, at_ms: i64) -> Settled {
        Settled {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            outcome,
            never_ran: false,
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: Some(self.started_at_ms),
            ended_at_ms: at_ms,
            tool_count: self.tool_count,
            attempts: self.attempt,
            account_waits: self.account.count,
        }
    }

    /// The attempt's tool process is gone on a failure that does not end the turn.
    pub fn park(self, wait: Wait, kind: String, reason: String, at_ms: i64) -> (Parked, TurnEvent) {
        let event = TurnEvent::Parked {
            wait: wait.clone(),
            kind: kind.clone(),
            reason: reason.clone(),
            at_ms,
        };
        // A wait for an account is counted, and all of them are bounded from the first.
        let account = if wait.is_for_an_account() {
            AccountWaits {
                count: self.account.count + 1,
                since_ms: self.account.since_ms.or(Some(at_ms)),
            }
        } else {
            self.account
        };
        let next = Parked {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: self.started_at_ms,
            attempts: self.attempt,
            backend_session: self.backend_session,
            tool_count: self.tool_count,
            wait,
            // Launch refusals pass through Running on their way to Parked. The
            // refusal proves this attempt did not run, whatever earlier attempts did.
            ran: self.ran_before || kind != crate::failures::NOT_STARTED,
            kind,
            reason,
            since_ms: at_ms,
            account,
            offline: self.offline,
        };
        (next, event)
    }
}

impl Parked {
    /// The wait is over: the next attempt starts.
    pub fn retry(self, at_ms: i64) -> (Starting, TurnEvent) {
        self.retry_as(at_ms, false)
    }

    /// The wait is over: the next attempt starts. `network_back`: the turn waited for the
    /// network, which was gone and is back: that attempt is no try against a bad line.
    pub fn retry_as(self, at_ms: i64, network_back: bool) -> (Starting, TurnEvent) {
        let next = Starting {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: self.started_at_ms,
            attempt: self.attempts + 1,
            backend_session: self.backend_session,
            tool_count: self.tool_count,
            account: self.account,
            offline: self.offline + u32::from(network_back),
            recovering: self.wait.is_for_an_account(),
            resuming: self.wait.resumes(),
            ran_before: self.ran,
            moved_at_ms: at_ms,
        };
        (
            next,
            TurnEvent::Retried {
                at_ms,
                network_back,
            },
        )
    }

    /// The wait did not end well: the turn ends on the failure it waited on.
    pub fn give_up(self, at_ms: i64) -> (Settled, TurnEvent) {
        let outcome = Outcome::Failed {
            reason: self.reason.clone(),
            kind: self.kind.clone(),
        };
        (
            self.ended(outcome.clone(), at_ms),
            TurnEvent::Settled { outcome, at_ms },
        )
    }

    /// Someone stopped the turn while it waited. There is no tool process to wait for.
    pub fn stop(self, by: String, at_ms: i64) -> (Settled, TurnEvent) {
        let outcome = Outcome::stopped(crate::control::Control::by(by));
        (
            self.ended(outcome.clone(), at_ms),
            TurnEvent::Settled { outcome, at_ms },
        )
    }

    fn ended(self, outcome: Outcome, at_ms: i64) -> Settled {
        Settled {
            id: self.id,
            message_seq: self.message_seq,
            origin: self.origin,
            never_ran: !self.ran && launch_failure(&outcome),
            outcome,
            accepted_at_ms: self.accepted_at_ms,
            started_at_ms: Some(self.started_at_ms),
            ended_at_ms: at_ms,
            tool_count: self.tool_count,
            attempts: self.attempts,
            account_waits: self.account.count,
        }
    }
}

fn launch_failure(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Failed { kind, .. } if crate::failures::never_started(kind))
}

impl TurnEvent {
    fn name(&self) -> &'static str {
        match self {
            Self::Accepted { .. } => "accepted",
            Self::Started { .. } => "started",
            Self::Bound { .. } => "bound",
            Self::Moved { .. } => "moved",
            Self::Parked { .. } => "parked",
            Self::Retried { .. } => "retried",
            Self::Settled { .. } => "settled",
        }
    }
}

impl Turn {
    pub fn id(&self) -> TurnId {
        match self {
            Self::Queued(t) => t.id,
            Self::Starting(t) => t.id,
            Self::Running(t) => t.id,
            Self::Parked(t) => t.id,
            Self::Settled(t) => t.id,
        }
    }

    /// Who asked for the turn.
    pub fn origin(&self) -> &Origin {
        match self {
            Self::Queued(t) => &t.origin,
            Self::Starting(t) => &t.origin,
            Self::Running(t) => &t.origin,
            Self::Parked(t) => &t.origin,
            Self::Settled(t) => &t.origin,
        }
    }

    /// The position in the agent's log of the message the turn answers.
    pub fn message_seq(&self) -> u64 {
        match self {
            Self::Queued(t) => t.message_seq,
            Self::Starting(t) => t.message_seq,
            Self::Running(t) => t.message_seq,
            Self::Parked(t) => t.message_seq,
            Self::Settled(t) => t.message_seq,
        }
    }

    pub fn state_name(&self) -> &'static str {
        match self {
            Self::Queued(_) => "queued",
            Self::Starting(_) => "starting",
            Self::Running(_) => "running",
            Self::Parked(_) => "parked",
            Self::Settled(_) => "settled",
        }
    }

    /// Whether the turn holds the agent: an agent runs one turn at a time, and a turn that
    /// waits for its next attempt is still that turn.
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Starting(_) | Self::Running(_) | Self::Parked(_))
    }

    /// What the turn's waits for an account have been so far.
    pub fn account_waits(&self) -> AccountWaits {
        match self {
            Self::Starting(t) => t.account,
            Self::Running(t) => t.account,
            Self::Parked(t) => t.account,
            Self::Queued(_) | Self::Settled(_) => AccountWaits::default(),
        }
    }

    /// How many of the turn's attempts followed a wait in which the network was gone.
    pub fn offline(&self) -> u32 {
        match self {
            Self::Starting(t) => t.offline,
            Self::Running(t) => t.offline,
            Self::Parked(t) => t.offline,
            Self::Queued(_) | Self::Settled(_) => 0,
        }
    }

    /// Whether a tool process works for the turn, or is being started for it. A turn between
    /// two attempts has none.
    pub fn has_process(&self) -> bool {
        matches!(self, Self::Starting(_) | Self::Running(_))
    }

    /// The turn a log begins with. Any other first event is an illegal transition.
    pub fn begin(event: &TurnEvent) -> Result<Self, IllegalTransition> {
        match event {
            TurnEvent::Accepted {
                turn,
                message_seq,
                origin,
                admission,
                at_ms,
                user_word,
                ..
            } => {
                let mut queued =
                    Queued::accept(*turn, *message_seq, origin.clone(), *admission, *at_ms).0;
                if let Some(mark) = user_word {
                    queued.user_word = *mark;
                }
                Ok(Self::Queued(queued))
            }
            other => Err(IllegalTransition {
                turn: TurnId(0),
                state: "nothing",
                event: other.name(),
            }),
        }
    }

    /// Replays one event read from the log.
    pub fn apply(self, event: &TurnEvent) -> Result<Self, IllegalTransition> {
        let illegal = |turn: &Self| IllegalTransition {
            turn: turn.id(),
            state: turn.state_name(),
            event: event.name(),
        };
        match (self, event) {
            (Self::Queued(t), TurnEvent::Started { at_ms, .. }) => {
                Ok(Self::Starting(t.start(*at_ms).0))
            }
            (
                Self::Queued(t),
                TurnEvent::Settled {
                    outcome: Outcome::Withdrawn { by },
                    at_ms,
                },
            ) => Ok(Self::Settled(t.withdraw(by.clone(), *at_ms).0)),
            (
                Self::Starting(t),
                TurnEvent::Moved {
                    activity: Activity::Thinking,
                    at_ms,
                },
            ) => Ok(Self::Running(t.running(*at_ms).0)),
            // An ended turn is as its log says it ended: nothing is read a second time.
            (Self::Starting(t), TurnEvent::Settled { outcome, at_ms }) => match outcome {
                Outcome::Failed { .. }
                | Outcome::Stopped { .. }
                | Outcome::Interrupted { .. }
                | Outcome::Replaced { .. } => Ok(Self::Settled(t.ended(outcome.clone(), *at_ms))),
                Outcome::Completed | Outcome::Withdrawn { .. } => Err(illegal(&Self::Starting(t))),
            },
            (Self::Running(t), TurnEvent::Bound { backend_session }) => {
                Ok(Self::Running(t.bind(backend_session.clone()).0))
            }
            (Self::Running(t), TurnEvent::Moved { activity, at_ms }) => {
                Ok(Self::Running(t.moved(activity.clone(), *at_ms).0))
            }
            (Self::Running(t), TurnEvent::Settled { outcome, at_ms }) => match outcome {
                Outcome::Completed
                | Outcome::Failed { .. }
                | Outcome::Stopped { .. }
                | Outcome::Interrupted { .. }
                | Outcome::Replaced { .. } => Ok(Self::Settled(t.ended(outcome.clone(), *at_ms))),
                Outcome::Withdrawn { .. } => Err(illegal(&Self::Running(t))),
            },
            (
                Self::Running(t),
                TurnEvent::Parked {
                    wait,
                    kind,
                    reason,
                    at_ms,
                },
            ) => Ok(Self::Parked(
                t.park(wait.clone(), kind.clone(), reason.clone(), *at_ms).0,
            )),
            (
                Self::Parked(t),
                TurnEvent::Retried {
                    at_ms,
                    network_back,
                },
            ) => Ok(Self::Starting(t.retry_as(*at_ms, *network_back).0)),
            // A turn that waits has no tool that could complete it.
            (Self::Parked(t), TurnEvent::Settled { outcome, at_ms }) => match outcome {
                Outcome::Failed { .. } | Outcome::Stopped { .. } | Outcome::Interrupted { .. } => {
                    Ok(Self::Settled(t.ended(outcome.clone(), *at_ms)))
                }
                Outcome::Completed | Outcome::Withdrawn { .. } | Outcome::Replaced { .. } => {
                    Err(illegal(&Self::Parked(t)))
                }
            },
            (state, _) => Err(illegal(&state)),
        }
    }

    /// Rebuilds a turn from its events, oldest first.
    pub fn replay<'a>(
        events: impl IntoIterator<Item = &'a TurnEvent>,
    ) -> Result<Option<Self>, IllegalTransition> {
        let mut turn: Option<Self> = None;
        for event in events {
            turn = Some(match turn {
                None => Self::begin(event)?,
                Some(current) => current.apply(event)?,
            });
        }
        Ok(turn)
    }
}

