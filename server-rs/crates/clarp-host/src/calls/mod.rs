//! Calls at the Host's edge: the record of a hands-free conversation with several agents.
//!
//! The rules are in [`clarp_kernel::calls`]. Here is where they are asked: by an app's
//! buttons (`POST /calls`, `/calls/add`, ...), by a message that carries its call
//! (`call_id` of a send), and by an agent's own tool. One request at a time: the calls are
//! read where the fleet keeps them when the first one comes, each phone's calls are kept
//! again when they changed, the apps are told of each change (`group-call`), and the agents
//! a change concerns find a quiet word about it in their conversations.
//!
//! The routes answer as the Python Host's do (`server/lib/routes/calls.py`,
//! `docs/group-calls.md`): the same statuses, bodies and words.
//!
//! And rings: an agent calls its owner ([`clarp_kernel::rings`], `docs/agent-rings.md`). The
//! phone shows an incoming call; answering starts a call with that agent, whose opening
//! line, voiced when the ring was placed, is heard first. A ring and the call it becomes
//! are one desk's, because an answer changes both.
//!
//! A ring may be held as a live voice call, and the owner may call an agent so: that is
//! [`live`], on the same desk and under the same lock.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Duration;

use clarp_kernel::calls::{At, Call, Calls, Contact};
use clarp_kernel::rings::{self, Rings};
use serde_json::Value;

use crate::fleet::Directory;

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    crate::kept::Kind::rows(
        KIND,
        crate::kept::Key::Plain,
        crate::kept::fits::<Vec<Call>>,
    ),
    crate::kept::Kind::book(RINGS, crate::kept::Key::Plain, crate::kept::json),
    // The ring's id, as text.
    crate::kept::Kind::book(
        "opening_by_call",
        crate::kept::Key::Plain,
        crate::kept::text,
    ),
    crate::kept::Kind::rows(
        "opening_history",
        crate::kept::Key::Plain,
        crate::kept::fits::<rings::Ring>,
    ),
];

pub mod generation;
pub mod live;
pub mod opening;
pub mod opening_launch;
pub(crate) mod tools;
mod desk;
mod routes;
mod transcript;
#[cfg(test)]
mod due_work_tests;

pub use desk::resume;
pub(crate) use live::{Voice, dial, dial_at};
pub use routes::{caller, routes};
use routes::{answered, ring_asked, text};

/// What became of a request to ring, under the desk's lock.
enum Placing {
    /// It is answered already: the ring its event rang before.
    Told(Value),
    /// A ring held as a live voice call: placed, with nothing voiced.
    Placed(Box<live::Placed>),
    /// An ordinary ring: its line is voiced, and then it is placed.
    ToVoice(rings::Admitted),
}

/// The kind of thing a phone's calls are, among what is left with the fleet.
const KIND: &str = "call";

/// What a phone without full scope is told.
const FULL_ONLY: &str = "Group calls require full-device authentication";

/// The kind of thing the rings are, and the names their parts are kept under.
const RINGS: &str = "ring";
const RINGS_KEPT: &str = "rings";
const AUDIT_KEPT: &str = "audit";
const SETTINGS_KEPT: &str = "settings";
const VOIP_KEPT: &str = "voip";
/// The phones that switched rings off for themselves, and the agents known to take the
/// user's calls live.
const PREFS_KEPT: &str = "prefs";
const TAKING_KEPT: &str = "taking";

/// How long after a ring is overdue its timer looks: by then it is overdue for certain.
const TIMER_SLACK: Duration = Duration::from_millis(500);
/// How long the one who placed a ring waits to hear what became of its push. The ring
/// rings either way.
const PUSH_WAIT: Duration = Duration::from_secs(25);

/// The calls and the rings of this Host.
struct Books {
    calls: Calls,
    rings: Rings,
    /// The agents known to take the user's calls live, as it is kept.
    taking: Option<String>,
    /// The sessions of the live calls that run now, by their call: how each is stopped.
    sessions: HashMap<String, live::Running>,
    /// The phones that hold a live call's socket now: one each.
    voices: HashSet<String>,
}

/// The desk of calls and rings. Its books are `None` until they were read where they are
/// kept.
/// The openings whose clip waits for its agent, by the agent's id: each ring, the kind of clip
/// and the admission it waits on.
type Unbound =
    std::collections::BTreeMap<String, Vec<(String, clarp_kernel::rings::binding::Kind, String)>>;

#[derive(Default)]
pub struct Desk {
    opening_turn: tokio::sync::Mutex<()>,
    /// The openings whose clip could not be bound at the start because their agent did not
    /// answer, by the agent's id: each ring and the admission it waits on. Recovered when that
    /// agent next hands a line over (`voice/held.rs`).
    unbound: tokio::sync::Mutex<Unbound>,
    tool_slots: std::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    books: tokio::sync::Mutex<Option<Books>>,
    /// Monotonic generation bumped whenever `books.rings` mutates, enabling lock-free steady-state
    /// live-voice audio frames when `books.rings` is unchanged since last verified.
    rings_generation: AtomicU64,
    /// Set once `recover_openings` confirms no pending unretired openings exist; cleared whenever
    /// an opening is written to `opening_history` or enters `admitted`/`intended`.
    openings_recovered: AtomicBool,
    /// Cached `live::Shelf::taking` scan keyed by `DirStamp` + per-profile `FileStamp`s.
    taking_cache: std::sync::Mutex<Option<live::CachedTaking>>,
    /// One ring is placed at a time: from the moment it is admitted until it rings, while
    /// its opening line is voiced. Reading and answering wait for nobody's voice.
    placing: tokio::sync::Mutex<()>,
    /// The rings whose agents wait to hear how they ended (`clarp-admin call ring --wait`):
    /// by the call of the tool that placed each, with the moment it was called.
    waited_for: std::sync::Mutex<HashMap<String, (String, i64)>>,
}

/// How long a tool that waits for its ring is remembered when it never asks again.
const WAIT_KEPT_MS: i64 = 5 * 60 * 1000;

/// What a request on the rings is given beside the books: the moment, the agents a name
/// may mean, any agent by its id, and a new id.
pub struct With<'a> {
    pub at: At<'a>,
    pub roster: &'a [Contact],
    pub known: &'a dyn Fn(&str) -> Option<rings::Caller>,
    pub new_id: &'a str,
    /// What of the Host a ring held as a live voice call is admitted and held by.
    pub world: rings::World<'a>,
    /// The live calls a request ended on their rings: their sessions are stopped before the
    /// books are let go of, so that a call is never retired and its session not told.
    pub stops: &'a RefCell<Vec<(String, String)>>,
}

impl With<'_> {
    fn people(&self) -> rings::People<'_> {
        rings::People {
            roster: self.roster,
            known: self.known,
        }
    }
}

pub(super) fn member_by_agent_id<'a>(
    directory: &'a Directory,
    agent_id: &str,
) -> Option<&'a std::sync::Arc<crate::fleet::Member>> {
    if let Some(member) = directory
        .named(agent_id)
        .filter(|member| member.record.agent_id == agent_id)
    {
        return Some(member);
    }
    directory
        .members
        .iter()
        .find(|member| member.record.agent_id == agent_id)
}

/// The agents that may be asked into a call: the ones an app shows as contacts.
fn roster(directory: &Directory) -> Vec<Contact> {
    let shown = directory
        .members
        .iter()
        .map(|member| &member.record)
        .filter(|record| record.archived_at_ms.is_none());
    shown
        .map(|record| Contact {
            session: record.session.clone(),
            agent_id: record.agent_id.clone(),
            persona: record.persona.clone(),
            helper: record.is_helper(),
        })
        .collect()
}

