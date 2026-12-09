//! A conversation as a client reads it: pages of the newest version of each thing.
//!
//! Every thing in a conversation has a revision, and a thing that changes gets a higher one. A
//! client keeps the highest revision it has seen and asks for what is newer. Revisions come from
//! the log: an item at position `seq` has revision `seq * REVISION_STEP`. A reply that is still
//! being written is not in the log; it takes the revisions in between, one for each change, and
//! the item that finally stores it is above them all.
//!
//! A row stands where its own item is, which is written once. What happens to it afterwards
//! is stored as parts that name it: the uses of the tools its message calls, that tool work
//! came after it, how its turn ended when it is the row that closed the turn. A row is read
//! as it is now, with its parts, and carries the revision of the newest of them: it changed
//! when that part was written, and a client that asks what is newer is given the row again.


use std::collections::{BTreeSet, HashMap};

use clarp_kernel::conversation::{Entry, Reply, ToolCall, TurnEnd};
use clarp_kernel::turn::{Origin, left_out_of_chats};
use clarp_ports::log::{AgentLog, Item};
use serde::{Deserialize, Serialize};

use crate::ActorError;

mod anchors;
mod imported_anchors;
mod paging;
mod reader;
pub(crate) mod resend;
mod split;
#[cfg(test)]
mod tests;

pub(crate) use anchors::AnchorCache;
pub(crate) use imported_anchors::ImportedAnchors;
pub(crate) use paging::{Span, after, delegation_baseline, older, revision_at, tail};
pub(crate) use reader::{one, visible_previews};
pub use split::mark_of;
pub(super) use split::{OpenRows, loosen_from, mixed, original_mark, split, split_by_the_user};
use split::joined_read;

/// The room between the revisions of two neighbouring log items, for what changes without
/// being stored.
pub const REVISION_STEP: u64 = 1 << 20;

/// Which things of a conversation a reader asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Which {
    #[default]
    All,
    /// Without what a watcher or the Host's own routine began. The apps read a chat this way:
    /// a page is counted in what is left, so a busy heartbeat cannot fill one and make a
    /// chat look as if it ended days ago.
    WithoutAutomated,
    WithoutCoordination,
    WithoutAutomatedOrCoordination,
    /// The app's /log read. Its submitted answers are shown on their form cards.
    Chat {
        include_automated: bool,
        hide_coordination: bool,
        /// When set, keep conversation rows only. The value says whether the agent
        /// can have a coordination audience.
        conversation_only: Option<bool>,
        /// The chat is a helper's: the turns other agents give it are its conversation
        /// ([`in_conversation_view`]).
        helper: bool,
    },
}

impl Which {
    pub fn chat(include_automated: bool) -> Self {
        Self::Chat {
            include_automated,
            hide_coordination: false,
            conversation_only: None,
            helper: false,
        }
    }

    /// The chat of a helper (`helper`), whose conversation is the turns other agents give it.
    /// The actor keeps a chat that was once read so a helper's ([`crate::Actor::chat_of`]), so
    /// a row's view stays what it was when the agent's role changes.
    pub fn of_helper(self, helper: bool) -> Self {
        match self {
            Self::Chat {
                include_automated,
                hide_coordination,
                conversation_only,
                ..
            } => Self::Chat {
                include_automated,
                hide_coordination: hide_coordination && !(helper && conversation_only.is_some()),
                conversation_only,
                helper,
            },
            _ => self,
        }
    }

    /// Conversation rows only. A helper's conversation is the agents' turns, so they are not
    /// hidden from it as coordination.
    pub fn conversation_view(self, can_have_coordination: bool) -> Self {
        match self {
            Self::Chat {
                include_automated,
                hide_coordination,
                helper,
                ..
            } => Self::Chat {
                include_automated,
                hide_coordination: hide_coordination && !helper,
                conversation_only: Some(can_have_coordination),
                helper,
            },
            _ => self,
        }
    }

    /// Whether it reads a helper's chat.
    pub fn is_helper_chat(self) -> bool {
        matches!(self, Self::Chat { helper: true, .. })
    }

    fn conversation_only(self) -> Option<bool> {
        match self {
            Self::Chat {
                conversation_only, ..
            } => conversation_only,
            _ => None,
        }
    }

    pub fn hide_coordination(self) -> Self {
        match self {
            Self::All => Self::WithoutCoordination,
            Self::WithoutAutomated => Self::WithoutAutomatedOrCoordination,
            Self::Chat {
                include_automated,
                conversation_only,
                helper,
                ..
            } => Self::Chat {
                include_automated,
                hide_coordination: true,
                conversation_only,
                helper,
            },
            _ => self,
        }
    }

    fn hides(self) -> bool {
        matches!(
            self,
            Self::WithoutCoordination
                | Self::WithoutAutomatedOrCoordination
                | Self::Chat {
                    hide_coordination: true,
                    ..
                }
        )
    }

    fn skips_form_answer(self, id: &str) -> bool {
        matches!(self, Self::Chat { .. }) && clarp_kernel::artifacts::forms::is_answer_row(id)
    }

    fn keeps(self, entry: &Entry) -> bool {
        let hides_automated = matches!(
            self,
            Self::WithoutAutomated
                | Self::WithoutAutomatedOrCoordination
                | Self::Chat {
                    include_automated: false,
                    ..
                }
        );
        !self.skips_form_answer(entry.id())
            && (!hides_automated || !left_out_of_chats(entry.origin_name()))
    }

    fn keeps_row(self, row: &Versioned) -> bool {
        self.conversation_only().is_none()
            && self.keeps(&row.entry)
            && (!self.hides() || row.coordination.is_none() || matches!(row.entry, Entry::Note(_)))
    }
}

/// How many items are read at a time when some of them are left out.
const CHUNK: usize = 256;

/// The rows of the messages read into a running turn, oldest first (issue 808), and how each
/// was read (issue 859), from the actor's kept walk of it: a read walks only what was written
/// since the last.
pub(crate) fn read_rows_of(
    log: &dyn AgentLog,
    cache: &AnchorCache,
    turn: u64,
) -> Result<Vec<(String, ReadAt)>, ActorError> {
    Ok(cache.anchors(log, turn, None, false)?.read_rows)
}

/// Rows that are conversation without needing to be a turn's anchor.
pub fn is_conversation(entry: &Entry, session_rows: Option<usize>) -> bool {
    conversation_in(entry, session_rows, false)
}

/// Whether a row is in a chat's conversation view. `for_agents`: the row's turn answers
/// another agent (its audience is the agents'). Such a turn is left out of the user's
/// conversation, except in a helper's chat (`helper`): the turns other agents give a helper are
/// what it is for, so they are its conversation, the message that began one as the user's own
/// is, and its answers anchor as a user's turn's do. Their audience stays the agents'.
pub fn in_conversation_view(
    entry: &Entry,
    session_rows: Option<usize>,
    for_agents: bool,
    helper: bool,
) -> bool {
    (!for_agents || (helper && given_by_an_agent(entry)))
        && conversation_in(entry, session_rows, helper)
}

/// Whether a row is of a turn another agent began: its message, and what the agent said and did
/// for it, which carry the origin of the turn. A turn the Host began on its own (a schedule, a
/// wake, a goal's continuation) is not, though it is for the agents too: its answers are no
/// conversation even in a helper's chat.
fn given_by_an_agent(entry: &Entry) -> bool {
    entry.origin_name() == "agent"
}

/// Rows that are conversation without needing to be a turn's anchor, in a helper's chat
/// (`helper`) or another.
pub(crate) fn conversation_in(entry: &Entry, session_rows: Option<usize>, helper: bool) -> bool {
    match entry {
        Entry::Message(message) => {
            (message.origin.is_user_send()
                || (helper && matches!(message.origin, Origin::Agent { .. })))
                && !clarp_kernel::artifacts::forms::is_answer_row(&message.id)
        }
        Entry::Note(_) => true,
        Entry::Notice(notice) => matches!(
            notice.code.as_str(),
            clarp_kernel::conversation::Notice::SYSTEM
                | clarp_kernel::conversation::Notice::TURN_FAILED
                | clarp_kernel::conversation::Notice::TRANSIT
        ),
        Entry::Reply(_) => session_rows.is_some(),
        Entry::Imported(import) => {
            session_rows.is_some()
                || clarp_kernel::chat_view::imported_is_conversation(&import.row)
                // A helper's chat that moved here: the messages other agents gave it came
                // as imported rows (issue 777).
                || (helper && import.row["role"] == "user" && import.row["origin"] == "agent")
        }
        _ => false,
    }
}

/// A thing of a conversation as it is now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Versioned {
    pub entry: Entry,
    pub revision: u64,
    pub ts_ms: i64,
    /// Still being written: it will change again, and what stores it will have the same id.
    pub live: bool,
    /// The turn this thing belongs to.
    pub turn_number: Option<u64>,
    /// How that turn ended, when this is the row that closed it.
    pub turn: Option<TurnEnd>,
    /// On a turn's conversation anchor (the answer to one of its messages), the number of rows
    /// omitted by that view for it.
    pub session_rows: Option<usize>,
    /// The uses of the tools a reply's message calls, as they are now, in its order.
    pub tools: Vec<ToolCall>,
    /// Tool work came after this reply in the same turn: it was said along the way.
    pub commentary: bool,
    /// The turn it belongs to answers another agent: that agent's id, empty for an agent of a
    /// peer Host. `None`: the user's turn, or no turn.
    pub coordination: Option<String>,
    /// The session of the agent's tool its turn ran in, where the Host knows it: the agent's
    /// own, or its conversation fork's (issue 718). Filled by the actor that reads the page.
    pub session: Option<String>,
    /// A message read into a turn other than its own (steered into it as it ran, or read with
    /// its own message at its start): that turn. Found from what the join wrote with the row,
    /// so the row never stands without it (issue 845).
    pub read_into: Option<ReadInto>,
}

/// The turn a message was read into, other than its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadInto {
    /// The turn's id as the live view names it (`turn_id`): the trace of its own message.
    pub trace_id: String,
    /// The turn's number.
    pub turn: u64,
    /// How it was read: with the turn's own message at its start, or steered in as it ran.
    pub at: ReadAt,
}

/// How a message was read into a turn other than its own (issue 859).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadAt {
    /// With the turn's own message, in the prompt the turn started with: it waited behind
    /// that message and the turn took it along (`Join::together`). It stands above the turn's
    /// work, as part of what the turn was asked, and splits none of it.
    Start,
    /// Into the tool's process as the turn ran: what the turn did before it answered what
    /// came before, and its work splits there.
    Steer,
}

impl ReadAt {
    /// The word clients are given (`read_into.at`, the live turn's `read_rows_at`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Steer => "steer",
        }
    }
}

impl Versioned {
    /// A thing by itself: no part of it is known, and no turn's end.
    pub fn of(entry: Entry, revision: u64, ts_ms: i64) -> Self {
        Self {
            turn_number: entry.turn(),
            entry,
            revision,
            ts_ms,
            live: false,
            turn: None,
            session_rows: None,
            tools: Vec::new(),
            commentary: false,
            coordination: None,
            session: None,
            read_into: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HiddenRun {
    pub messages: usize,
    pub exchanges: usize,
    pub senders: BTreeSet<String>,
    pub capped: bool,
}

/// A page of a conversation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Page {
    pub entries: Vec<Versioned>,
    /// The cursor for the next question: nothing in this page is newer than this, and when
    /// `has_more` is set, the things after it are still to be asked for.
    pub latest_revision: u64,
    /// For the newest page and for older history: there is more before the first entry. For
    /// "what is newer": there is more after the last.
    pub has_more: bool,
    /// The newest revision the conversation has at all.
    pub head_revision: u64,
    /// The revision the conversation begins after: 0, or where the agent was last started
    /// again. A reader that holds a revision up to this one holds a conversation that ended.
    pub begins_after: u64,
    pub hidden_before: HashMap<String, HiddenRun>,
    pub hidden_after: Option<HiddenRun>,
    /// It was read as a helper's chat ([`in_conversation_view`]): the view of each row is told
    /// so too.
    pub helper_chat: bool,
}

impl Page {
    /// Whether a reader that holds the revision `held` (the cursor an earlier page gave it)
    /// holds a conversation that has ended: a revision this conversation never reached, above
    /// its head, or one at or below where it begins, since the agent was started again after
    /// it. Such a reader is told to drop what it has and read the conversation anew: a page of
    /// changes cannot say that a row is gone. A reader that holds nothing (0) asks for the
    /// newest page, and is not asked this.
    pub fn ended_for(&self, held: u64) -> bool {
        held > self.head_revision || held <= self.begins_after
    }
}

/// A reply that is being written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Draft {
    pub id: String,
    pub turn: u64,
    pub text: String,
    pub revision: u64,
    pub ts_ms: i64,
    /// Who asked for the turn that writes it.
    pub origin: Origin,
}

impl Draft {
    fn versioned(&self) -> Versioned {
        let reply = Entry::Reply(Reply {
            id: self.id.clone(),
            turn: self.turn,
            text: self.text.clone(),
            trace_id: None,
            origin: self.origin.clone(),
            tools: Vec::new(),
            backend_session: None,
        });
        Versioned {
            live: true,
            ..Versioned::of(reply, self.revision, self.ts_ms)
        }
    }
}

/// Where a thing that has several versions in a page stands in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Where it first appeared: the order in which a chat shows things.
    First,
    /// Where its newest version is: the order in which changes happened.
    Newest,
}

fn corrupt(item: &Item, error: serde_json::Error) -> ActorError {
    ActorError::Corrupt(format!(
        "log item {} is not what its kind says: {error}",
        item.seq
    ))
}
