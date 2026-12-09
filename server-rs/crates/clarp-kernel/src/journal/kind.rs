//! What an item in an agent's log is. The numbers are permanent once a log holds them.

use clarp_ports::log::Kinds;

// Keep the on-disk numbers and the test's inventory in one declaration,
// including kinds outside any contiguous read range.
macro_rules! recorded_kinds {
    ($($(#[$doc:meta])* const $name:ident = $number:literal;)*) => {
        $($(#[$doc])* pub const $name: u16 = $number;)*
        #[cfg(test)]
        pub(super) const RECORDED: &[(&str, u16)] = &[$((stringify!($name), $name)),*];
    };
}

recorded_kinds! {
    /// An [`AgentEvent`](crate::agent::AgentEvent) as JSON.
    const AGENT_EVENT= 1;
    /// A [`SpoolCursor`](super::SpoolCursor) as JSON: how far into a turn's spool the log has got.
    const SPOOL_CURSOR= 2;
    /// A [`Message`](crate::conversation::Message) that waits its turn outside the conversation.
    /// When its turn starts, the same message is written again as a [`MESSAGE`]: that is the
    /// moment it enters the conversation, and where it stands in it.
    const WAITING= 3;
    /// The note a repair left on the agent's state: an
    /// [`AgentEvent::Repaired`](crate::agent::AgentEvent::Repaired) as JSON. Kept apart from
    /// [`AGENT_EVENT`] so that a build that does not know the note passes it by, as it passes
    /// by every kind a newer build wrote, and still opens the agent.
    const NOTE= 4;
    /// The queue item whose row was written in this append. Older readers skip this marker.
    const QUEUE_SHOWN= 5;
    /// A pending Transit checkpoint intent. Older readers skip it before replaying turns.
    const TRANSIT_CHECKPOINT_INTENT= 6;
    /// A [`Message`](crate::conversation::Message) to the agent.
    const MESSAGE= 100;
    /// A [`Reply`](crate::conversation::Reply) of the agent.
    const REPLY= 101;
    /// A [`ToolCall`](crate::conversation::ToolCall) that is a row by itself: a call no
    /// message of the agent carries, and every call written before messages were rows.
    const TOOL= 102;
    /// A [`Notice`](crate::conversation::Notice) from the Host.
    const NOTICE= 103;
    /// An [`Imported`](crate::conversation::Imported) row: one this agent's conversation had on
    /// the Host it came from, kept as that Host served it.
    const IMPORTED= 104;
    /// A [`TurnEnd`](crate::conversation::TurnEnd): how a turn ended, for the row that closed it.
    const TURN_END= 110;
    /// A [`ToolCall`](crate::conversation::ToolCall) that names the reply its message is: a
    /// part of that row, written when the call starts and again when it ends.
    const TOOL_USE= 111;
    /// A [`Commentary`](crate::conversation::Commentary): tool work came after a reply in the
    /// same turn, for that reply's row.
    const COMMENTARY= 112;
    /// A change to helper cells on a parent message. Its place in a
    /// conversation page is still the original row.
    const HELPER_CELLS= 113;
    /// A hidden row whose turn the user joined. Its row stays where it was written.
    const AUDIENCE_ROW= 114;
    /// A row the Host now shows otherwise than when the apps first read it, named by its
    /// id: the row is sent again where it stands. An empty one only marks that a pass of
    /// such sendings was made.
    const RESENT_ROW= 115;
    /// A [`Note`](crate::conversation::Note): what an agent left for its user from a turn
    /// (`POST /agent-notes`). A row of the conversation, as a reply is.
    const AGENT_NOTE= 105;
    /// Which message a trace belongs to: its id, sender and origin, keyed by the trace
    /// ([`super::trace_key`]), written with the message. A send that names a trace another
    /// message has is refused by one look by key.
    const TRACE= 900;
    /// A coordination turn that the user joined. The original sender mark remains.
    const MIXED_TURN= 901;
    const TEAM_PROMPT= 902;
    const TEAM_EFFECT= 903;
    const TEAM_CURSOR= 904;
    /// The goal mirror and thread ownership for the persistent Codex lane.
    const NATIVE_GOAL= 905;
    /// An internal turn reservation, without a synthetic row in the conversation.
    const NATIVE_GOAL_ATTEMPT= 906;
    /// The agent's conversation fork (issue 718): the short-lived copy of its tool's
    /// session that answers the user while the agent works for other agents, keyed by
    /// [`FORK_LANE`]. The newest is the one that counts.
    const FORK= 907;
    /// The agent's chat is a helper's, keyed by [`HELPER_CHAT_KEY`], written once when it was
    /// first read as one: the turns other agents gave it are its conversation from then on,
    /// whatever its role becomes, so a row that entered that view never leaves it.
    const HELPER_CHAT= 908;

    /// A [`JobRecord`](crate::jobs::JobRecord): a background job as a change left it.
    const JOB= 300;
    const PROVIDER_JOBS= 301;
    /// A [`GoalRecord`](crate::goals::GoalRecord) as JSON: what one change set in one of the
    /// agent's plans.
    const GOAL= 400;
    /// An event or keyed ledger index in the owner’s log.
    const GOAL_LEDGER= 800;
    /// An [`ArtifactRecord`](crate::artifacts::ArtifactRecord) as JSON: an artifact of the
    /// agent's as a change left it.
    const ARTIFACT= 500;
    /// An [`Asset`](crate::media::Asset) as JSON: a file the agent published.
    const MEDIA= 600;
    /// A [`Line`](crate::spoken::Line) as JSON: a line the agent says aloud, as a change
    /// left it.
    const LINE= 700;
}

/// What an agent is rebuilt from.
pub const MACHINERY: Kinds = Kinds::range(1, 99);
/// The agent's background jobs.
pub const JOBS: Kinds = Kinds::range(300, 399);
/// The agent's goals and plans.
pub const GOALS: Kinds = Kinds::range(400, 499);
/// What the agent made for its user and what it asks its user.
pub const ARTIFACTS: Kinds = Kinds::range(500, 599);
/// The files the agent published for its user to see.
pub const PUBLISHED: Kinds = Kinds::range(600, 699);
/// What the agent says aloud.
pub const SPEECH: Kinds = Kinds::range(700, 799);
/// What a conversation is read from.
pub const CONVERSATION: Kinds = Kinds::range(100, 199);
/// The rows of a conversation: what a page of a chat is counted in. An item of one of
/// these kinds is where its row stands. What changes a row afterwards is an item of
/// another kind that names the row: its tools' uses, what followed it, how its turn ended.
pub const ROWS: Kinds = Kinds::range(MESSAGE, AGENT_NOTE);
/// The key of the agent's conversation fork, as it stands now.
pub const FORK_LANE: &str = "fork-lane";
/// The key of the mark that the agent's chat is a helper's ([`HELPER_CHAT`]).
pub const HELPER_CHAT_KEY: &str = "helper-chat";
