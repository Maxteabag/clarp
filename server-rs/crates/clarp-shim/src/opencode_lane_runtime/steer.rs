//! OpenCode steered-message ordering, compaction proofs, and ascending message-id generation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};

use clarp_tool_args::opencode::compaction;
use serde_json::Value;

/// What the lane saw of the order OpenCode stored the turn's messages in, by the order of the
/// events it told them with, never by an id or a clock (issue 878). OpenCode tells each message
/// as it stores it (`session/session.ts` 629-633, `updateMessage` then its `message.updated`),
/// and the lane reads one stream of them, so the order of those events is its store order. A
/// steer's own post says nothing of when it was stored: `prompt_async` answers before the message
/// is stored (`server/routes/instance/httpapi/handlers/session.ts` 311-329, the prompt forked;
/// `session/prompt.ts` 635, `createUserMessage`, stores it later).
#[derive(Default, Clone)]
pub(super) struct StoreOrder {
    /// The turn's own steers OpenCode has told as stored.
    stored: BTreeSet<String>,
    /// The last assistant message OpenCode told was its compaction's summary ([`compaction`]).
    after_summary: bool,
    /// OpenCode's own messages to go on after a compaction (`session/compaction.ts`: the user
    /// message it stores after its summary), each with the turn's steers it had told as stored
    /// before it.
    pub(super) go_on: BTreeMap<String, BTreeSet<String>>,
}

impl StoreOrder {
    /// A `message.updated` of the turn's session.
    pub(super) fn told(&mut self, info: &Value, steered: &[(String, String)]) {
        match (info["role"].as_str(), info["id"].as_str()) {
            (Some("assistant"), _) => self.after_summary = compaction(info),
            (Some("user"), Some(id)) if steered.iter().any(|(steer, _)| steer == id) => {
                self.stored.insert(id.to_owned());
            }
            (Some("user"), Some(id)) if self.after_summary => {
                self.go_on.insert(id.to_owned(), self.stored.clone());
                self.after_summary = false;
            }
            _ => {}
        }
    }
}

/// Whether an answer to the user message `parent` took the steered message `message` in.
/// OpenCode reads every user message stored since its last answer together and names the last of
/// them as the answer's parent (issue 862), so an answer takes in each message up to and including
/// its parent. The lane's message ids and OpenCode's are of one ascending form (`MessageIds`): a
/// message was stored at or before `parent` when its id sorts at or before it.
pub(super) fn taken_in(message: &str, parent: &str) -> bool {
    parent.starts_with("msg_") && message <= parent
}

/// Whether the session's stored message `list` proves that OpenCode took `message` in: it holds
/// an answer whose parent is `message` or one of the turn's own steers `posted` after it, in the
/// order the lane posted them. OpenCode answers the last message it took in, and takes in every
/// message stored before it (issue 862), so such an answer is certain, whatever the ids or the
/// clock say. An answer to a message not of this turn proves nothing, but for one: OpenCode's
/// own message that tells it to go on after it compacted its context, for the steers the lane saw
/// it store before that ([`after_compaction`]).
pub(super) fn proven(
    list: &Value,
    posted: &[(String, String)],
    order: &StoreOrder,
    message: &str,
) -> bool {
    let Some(own) = posted.iter().position(|(steered, _)| steered == message) else {
        return false;
    };
    let stored = list.as_array().map_or(&[][..], Vec::as_slice);
    let answered: Vec<&str> = stored
        .iter()
        .filter(|stored| stored["info"]["role"] == "assistant" && !compaction(&stored["info"]))
        .filter_map(|stored| stored["info"]["parentID"].as_str())
        .collect();
    posted[own..]
        .iter()
        .any(|(steered, _)| answered.contains(&steered.as_str()))
        || answered
            .iter()
            .any(|parent| after_compaction(stored, order, parent, message))
}

/// Whether the session's stored message `list` holds an answer whose parent is `message` itself:
/// OpenCode's own record that it read exactly those words. Every other proof ([`proven`],
/// [`taken_in`]) infers it from another message, which may have been stored while `message` never
/// was (a post answers before it is stored), so it is no confirmation after a Stop (issue 933).
pub(super) fn answered_itself(list: &Value, message: &str) -> bool {
    list.as_array().into_iter().flatten().any(|stored| {
        stored["info"]["role"] == "assistant"
            && !compaction(&stored["info"])
            && stored["info"]["parentID"].as_str() == Some(message)
    })
}

/// Whether `parent` is OpenCode's own message that tells it to go on after it compacted its
/// context, and `message` a steer of the turn's own OpenCode stored before it: then the answer to
/// it took `message` in (issue 878). OpenCode's answer after a compaction names that message as
/// its parent, not the steers it read, and it answers from all that was stored since its
/// compaction (`session/message-v2.ts`, `filterCompacted`): a steer stored while it wrote its
/// summary too. "Stored before" is the lane's own event order ([`StoreOrder`]), never an id. The
/// stored list must agree that `parent` is that message: a user message whose last assistant
/// message before it is a compaction's summary. A steer the lane did not see stored before it
/// is not proven by it, and runs once as a turn of its own: a repeat is rare, a lost word worse.
fn after_compaction(stored: &[Value], order: &StoreOrder, parent: &str, message: &str) -> bool {
    if !order
        .go_on
        .get(parent)
        .is_some_and(|before| before.contains(message))
    {
        return false;
    }
    let Some(go_on) = stored
        .iter()
        .position(|kept| kept["info"]["id"].as_str() == Some(parent))
    else {
        return false;
    };
    stored[go_on]["info"]["role"] == "user"
        && stored[..go_on]
            .iter()
            .rev()
            .find(|kept| kept["info"]["role"] == "assistant")
            .is_some_and(|summary| compaction(&summary["info"]))
}

/// What the idle that ends a turn found of its unread steered words.
pub(super) enum Settle {
    /// None is left unread or untaken back: the turn ends.
    Done,
    /// The session runs again: its events come, and the turn stays open for them.
    Runs,
    /// An answer took them in by message order alone, with no run seen yet.
    ByOrder,
}

/// Whether an answer of a session's message `list` took in any of `messages` ([`taken_in`]).
pub(super) fn any_taken_in(list: &Value, messages: &[(String, String)]) -> bool {
    list.as_array().into_iter().flatten().any(|message| {
        message["info"]["role"] == "assistant"
            && !compaction(&message["info"])
            && message["info"]["parentID"].as_str().is_some_and(|parent| {
                messages
                    .iter()
                    .any(|(steered, _)| taken_in(steered, parent))
            })
    })
}

/// Names the messages the lane posts, in OpenCode's ascending form: `msg_`, twelve hex digits of
/// the time in milliseconds times 4096 plus a count within that millisecond, then fourteen
/// letters and digits at random. OpenCode orders a session's messages by their ids, so steered
/// words sort after what the turn said before them, as a message OpenCode named would.
#[derive(Default)]
pub(super) struct MessageIds {
    ms: i64,
    count: u64,
}

impl MessageIds {
    const LETTERS: &'static [u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    pub(super) fn next(&mut self, now_ms: i64) -> io::Result<String> {
        if now_ms != self.ms {
            self.ms = now_ms;
            self.count = 0;
        }
        self.count += 1;
        let ms = u64::try_from(now_ms).unwrap_or_default();
        let stamp = ms.wrapping_mul(0x1000).wrapping_add(self.count) & 0xFFFF_FFFF_FFFF;
        let mut random = [0u8; 14];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let tail: String = random
            .iter()
            .map(|b| Self::LETTERS[usize::from(*b) % Self::LETTERS.len()] as char)
            .collect();
        Ok(format!("msg_{stamp:012x}{tail}"))
    }
}
