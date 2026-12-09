//! The fleet: which agents this Host has.
//!
//! One thread owns the list. It is the only writer of the fleet's tables, and it publishes the
//! list as a whole whenever it changes, so that everyone else reads a list that is complete and
//! never waits for the fleet to find an agent.

pub(crate) mod delegations;

use clarp_kernel::kept_portraits::Portrait;
use clarp_kernel::launch_directories::{self as launches, Ledger, Owners};
const LAUNCH_USAGE: &str = "launch-path-usage";
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use clarp_actor::Profile;
use clarp_kernel::devices::{self, PushBook, PushRow};
use clarp_kernel::personas::{self, Book, Kept, Look, Made, Owner, PERSONALITY_MOST, Wanted};
use clarp_kernel::voice_names::Snapshot as VoiceCatalogue;
use clarp_kernel::{helpers, languages, python, roster};
use clarp_ports::blobs::Blobs;
use clarp_ports::clock::Clock;
use clarp_ports::codec::CodecSet;
use clarp_ports::kv::KeyValue;
use clarp_ports::log::LogEngine;
use clarp_protocol::requests::CreateAgentRequest;
use clarp_speech::listen::strip;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use crate::agent::{self, AgentHandle, Answer, Setup, Unavailable};
use crate::config::Config;
use crate::hub::Hub;
use crate::ids;
use crate::launcher::Launcher;
use crate::pairing::{self, Device, Issued, Paired, PendingCode, Scope};
use crate::pusher::Pusher;
use crate::revisions::Revisions;
use crate::wire;
pub(crate) mod computer_jobs;
pub(crate) mod portrait_jobs;
mod voice_migration;

pub(crate) enum VoiceMigration {
    Plan,
    Reviewed(String),
    AtStart,
}

use clarp_kernel::jobs::{Job, JobChange, JobCommand};
pub use computer_jobs::{ComputerJob, ComputerJobRefusal, JobOwner};

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    crate::kept::Kind::table(
        AGENTS,
        crate::kept::Policy::Rows,
        crate::kept::Key::Plain,
        crate::kept::fits::<AgentRecord>,
    ),
    crate::kept::Kind::table(
        DEVICES,
        crate::kept::Policy::Rows,
        crate::kept::Key::Plain,
        crate::kept::fits::<Device>,
    ),
    crate::kept::Kind::table(
        PUSH,
        crate::kept::Policy::Rows,
        crate::kept::Key::Secret,
        crate::kept::fits::<PushRow>,
    ),
    crate::kept::Kind::table(
        PERSONAS,
        crate::kept::Policy::Rows,
        crate::kept::Key::Plain,
        crate::kept::fits::<Made>,
    ),
    crate::kept::Kind::table(
        LOOKS,
        crate::kept::Policy::Rows,
        crate::kept::Key::Plain,
        crate::kept::fits::<Look>,
    ),
    crate::kept::Kind::table(
        PEERS,
        crate::kept::Policy::Rows,
        crate::kept::Key::Plain,
        crate::kept::fits::<Peer>,
    ),
    crate::kept::Kind::table(
        SETTINGS,
        crate::kept::Policy::Book,
        crate::kept::Key::Plain,
        crate::kept::text,
    ),
    crate::kept::Kind::table(
        JOBS,
        crate::kept::Policy::Book,
        crate::kept::Key::Plain,
        crate::kept::text,
    ),
    crate::kept::Kind::table(
        CODES,
        crate::kept::Policy::Book,
        crate::kept::Key::Secret,
        crate::kept::fits::<PendingCode>,
    ),
    crate::kept::Kind::book(
        LAUNCH_USAGE,
        crate::kept::Key::Secret,
        crate::kept::fits::<launches::Usage>,
    ),
    crate::kept::Kind::book(
        "opening_by_turn",
        crate::kept::Key::Plain,
        crate::kept::json,
    ),
];

/// The voice timeline's events and their sequence, written here and declared by its desk
/// (`voices::KEPT`).
pub(crate) const VOICE_EVENTS: &str = "voice-events";
pub(crate) const VOICE_SEQUENCE: &str = "voice-event-sequence";

pub(crate) const AGENTS: &str = "agent";
const SETTINGS: &str = "setting";
const FOCUS: &str = "focus";
/// Pairing codes that wait to be handed in, by the digest of the code.
const CODES: &str = "pairing-code";
/// Paired devices, by device id.
pub(crate) const DEVICES: &str = "device";
pub(crate) const JOBS: &str = "job";
/// The register of push devices: one row for each token, under the token.
const PUSH: &str = "push";
/// The other Hosts this one may write to, by the name the owner gave each.
const PEERS: &str = "peer";
/// The personas the owner made, by their ids.
const PERSONAS: &str = "persona";
/// How the owner made built-in personas look, by their ids.
const LOOKS: &str = "persona-look";

/// How long a tool gets to end by itself when its turn is stopped.
const STOP_GRACE_MS: u64 = 5_000;

/// What the fleet knows about an agent: who it is, not what it is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRecord {
    pub agent_id: String,
    /// The agent's name in every request. Unique among the agents of a Host.
    pub session: String,
    /// The agent's name as a person reads it.
    pub persona: String,
    pub backend: String,
    pub cwd: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    /// An explicit empty selection is kept apart from an agent that was never configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    /// Changes when the agent starts a new conversation: clients then drop what they cached.
    pub conversation_id: String,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ledger_retired: bool,
    /// The user muted it: what it says is marked unread and pages nobody.
    #[serde(default, skip_serializing_if = "is_false")]
    pub muted: bool,
    /// Epoch ms until which the owner snoozed this chat across every app (feature `chat_snooze`).
    /// Cleared automatically when the time passes or a new message of the agent arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<i64>,
    /// It is woken from time to time to look at what it has standing (the heartbeat).
    #[serde(default, skip_serializing_if = "is_false")]
    pub heartbeat_enabled: bool,
    /// Created for a test and omitted from experience watching.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_test: bool,
    /// When the agent was put away, when it is. It keeps everything and can still be
    /// written to; the apps leave it out of their lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<i64>,
    /// Who put it away, while it is: an agent (by its session and id), the owner, or the Host
    /// itself. Taken off when it is taken back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_by: Option<ArchivedBy>,
    /// The agent that made this one, by its id, when one did. It stays when that agent
    /// is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    /// The parent's turn id (`trace_id` or turn number) that was running when this helper was
    /// created (issue 903).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
    /// `helper`: made by another agent to do one piece of work. Nothing: an agent like
    /// any other.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    /// Its chat was a helper's, and stays one when its role changes ([`Self::is_helper_chat`]):
    /// the turns other agents gave it are its conversation and are shown, so nothing that
    /// entered its Conversation view leaves it (issue 745).
    #[serde(default, skip_serializing_if = "is_false")]
    pub helper_chat: bool,
    /// It has a job of maintenance and is no agent to chat with ([`clarp_kernel::janitors`]).
    /// It is a member of the fleet and not of the roster: the apps list it apart.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_janitor: bool,
    /// Anonymous system-owned internal agent for Oracle primary handling: never shown in
    /// user-facing rosters, chat lists, contacts, or notifications.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_oracle_internal: bool,
    /// How a helper's work stands ([`clarp_kernel::helpers`]). Nothing for an agent that
    /// is no helper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_state: Option<String>,
    /// When a helper's work was over, while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_completed_at_ms: Option<i64>,
    /// The latest turn already accounted for when checking for a missing helper report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_accounted_turn: Option<u64>,
    /// The voice it was made with, as it was named: kept for the day this Host speaks.
    /// `{}` is the Python Host's word for none of its own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub voice_id: String,
    /// How it speaks: the clause its tool is told with its name. It is the agent's from
    /// the day it is made, and stays when the agent is given another name. Empty: as the
    /// persona of its name speaks.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub personality: String,
    /// How much it says while it works, when its answer is read aloud: from 0, a line when
    /// it begins and one when it is done, to 3, all along.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub narration: i64,
    /// The symbol it is shown with where it has no picture of its own. Empty: none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub avatar_symbol: String,
    /// The digest of the picture it has of its own: the one it was given when it was made,
    /// else the one its persona had then. It is kept under that digest, and the beginning
    /// of it is what the picture's address carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// The portraits it keeps: the picture it wears, once a change has recorded it, and
    /// the ones chosen beside it from what it published (`clarp_kernel::kept_portraits`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub portraits: Vec<Portrait>,
    /// The Codex home of a Codex agent bound to a model provider of its own: an absolute
    /// directory whose `config.toml` defines `codex_provider`. Its turns run with this
    /// `CODEX_HOME` and on that provider, and on no other ([`clarp_backend::own_provider`]).
    /// Set with `codex_provider`, or neither. Empty: the machine's own Codex.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub codex_home: String,
    /// The provider such an agent runs on, by the name its `config.toml` defines.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub codex_provider: String,
    /// The isolated profile directory of an `agy-acp` agent bound to a model provider of its own:
    /// an absolute directory whose `provider.toml` declares `agy_provider`. Its turns run with
    /// `--gemini-dir` and `--app-data-dir` inside this directory and never on the machine's own
    /// Antigravity profile ([`clarp_backend::own_provider::AgyOwnProvider`]).
    /// Set with `agy_provider`, or neither. Empty: the machine's own Antigravity.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agy_home: String,
    /// The provider such an `agy-acp` agent runs on, matching `provider` in `provider.toml`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agy_provider: String,
    /// Whether what it says may be spoken by a speech provider in the cloud. `None`: as its
    /// kind has it ([`AgentRecord::speaks_to_cloud`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_speech: Option<bool>,
    /// The agents (by id) the owner lets read the words of this agent while it is bound to a
    /// provider of its own, beside itself and the agents bound as it is
    /// ([`crate::bound_privacy`]). Kept when the binding is let go, and of no use until it is
    /// bound again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<String>,
}

/// Who put an agent away ([`AgentRecord::archived_by`]), as the apps are told it:
/// `{"kind": "agent", "session", "agent_id"}`, `{"kind": "owner"}`, `{"kind": "host-token"}` or
/// `{"kind": "host"}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedBy {
    /// `agent`, `owner`, `host-token` or `host`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_id: String,
}

impl ArchivedBy {
    /// An agent, from its own verified turn.
    pub fn agent(session: &str, agent_id: &str) -> Self {
        Self {
            kind: "agent".into(),
            session: session.into(),
            agent_id: agent_id.into(),
        }
    }

    /// The owner: a paired device of his, or an app of his on this machine
    /// (`POST /agent-archive`).
    pub fn owner() -> Self {
        Self {
            kind: "owner".into(),
            ..Self::default()
        }
    }

    /// The Host's own token, presented by no app: a script, or `clarp-admin` with it.
    pub fn host_token() -> Self {
        Self {
            kind: "host-token".into(),
            ..Self::default()
        }
    }

    /// The Host itself (a helper's grace period ended, a janitor's rule).
    pub fn host() -> Self {
        Self {
            kind: "host".into(),
            ..Self::default()
        }
    }

    /// As a line of the Host's log says it.
    pub fn said(&self) -> String {
        if self.kind == "agent" {
            format!("{} ({})", self.session, self.agent_id)
        } else {
            self.kind.clone()
        }
    }
}

/// A validated binding of an agent to a model provider of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentBinding {
    Codex(clarp_backend::own_provider::OwnProvider),
    Agy(clarp_backend::own_provider::AgyOwnProvider),
}

impl AgentBinding {
    pub fn admits(&self) -> Result<(), String> {
        match self {
            Self::Codex(own) => own.admits(),
            Self::Agy(own) => own.admits(),
        }
    }
}

impl AgentRecord {
    /// The agent's role, as the contract names it.
    pub fn role(&self) -> &str {
        if self.role.is_empty() {
            "agent"
        } else {
            &self.role
        }
    }

    pub fn is_helper(&self) -> bool {
        self.role == "helper"
    }

    /// Whether its chat is a helper's: it is a helper, or was one. The turns other agents give
    /// a helper are its conversation, and stay so when its role changes.
    pub fn is_helper_chat(&self) -> bool {
        self.is_helper() || self.helper_chat
    }

    /// Gives it another role. A chat that was a helper's stays one.
    pub fn change_role(&mut self, role: String) {
        self.helper_chat = self.is_helper_chat();
        self.role = role;
    }

    /// Active snooze deadline if it has not yet passed at `now_ms`.
    pub fn active_snoozed_until(&self, now_ms: i64) -> Option<i64> {
        self.snoozed_until.filter(|until| *until > now_ms)
    }

    /// Whether either half of a Codex own-provider binding is set.
    pub fn codex_bound(&self) -> bool {
        !self.codex_home.is_empty() || !self.codex_provider.is_empty()
    }

    /// Whether either half of an Antigravity own-provider binding is set.
    pub fn agy_bound(&self) -> bool {
        !self.agy_home.is_empty() || !self.agy_provider.is_empty()
    }

    /// Whether it is bound to a model provider of its own: either half of a binding is set,
    /// usable or not. What it says and does goes to no model or service of the Host's.
    pub fn bound(&self) -> bool {
        self.codex_bound() || self.agy_bound()
    }

    /// The `(kind, home, provider)` tuple identifying this agent's binding for `bound_privacy`.
    /// Two agents share a binding iff both are bound to the same tool kind, home, and provider.
    pub fn bound_identity(&self) -> (&str, &str, &str) {
        if self.agy_bound() && !self.codex_bound() {
            (
                clarp_backend::agy_acp::ID,
                &self.agy_home,
                &self.agy_provider,
            )
        } else if self.codex_bound() && !self.agy_bound() {
            ("codex", &self.codex_home, &self.codex_provider)
        } else {
            ("", "", "")
        }
    }

    /// The bound provider name, whichever tool is bound (empty if unbound or ambiguous).
    pub fn bound_provider_name(&self) -> &str {
        self.bound_identity().2
    }

    /// The home and provider it is bound to: `None` for an agent that is not bound, and
    /// `Err` (why, in the words of a provider mismatch) for one whose binding cannot be used:
    /// half of one, one that is malformed, mixed Codex/AGY, or mismatched with its backend.
    /// Every place that starts its tool asks this one question, and starts nothing on an `Err`.
    pub fn binding(&self) -> Result<Option<AgentBinding>, String> {
        if !self.bound() {
            return Ok(None);
        }
        let unusable = |why: &str| {
            clarp_kernel::failures::provider_mismatch(&format!(
                "the agent's binding to a model provider of its own cannot be used: {why}"
            ))
        };
        if self.codex_bound() && self.agy_bound() {
            return Err(unusable(
                "an agent cannot be bound to both Codex and Antigravity providers",
            ));
        }
        if self.codex_bound() {
            if self.backend != "codex" {
                return Err(unusable("only a Codex agent can be bound to codex_home"));
            }
            return clarp_backend::own_provider::OwnProvider::new(
                &self.codex_home,
                &self.codex_provider,
            )
            .map(|own| Some(AgentBinding::Codex(own)))
            .map_err(|why| unusable(&why));
        }
        if self.backend != clarp_backend::agy_acp::ID {
            return Err(unusable("only an agy-acp agent can be bound to agy_home"));
        }
        clarp_backend::own_provider::AgyOwnProvider::new(&self.agy_home, &self.agy_provider)
            .map(|own| Some(AgentBinding::Agy(own)))
            .map_err(|why| unusable(&why))
    }

    /// Codex-specific binding view for the Codex lane.
    pub fn codex_binding(
        &self,
    ) -> Result<Option<clarp_backend::own_provider::OwnProvider>, String> {
        match self.binding()? {
            Some(AgentBinding::Codex(own)) => Ok(Some(own)),
            Some(AgentBinding::Agy(_)) => Err(clarp_kernel::failures::provider_mismatch(
                "the agent's binding is for Antigravity, not Codex",
            )),
            None => Ok(None),
        }
    }

    /// Whether what it says may be spoken by a speech provider in the cloud: as it was set,
    /// else never for an agent bound to a provider of its own (whose words are kept off every
    /// service but that one), and always for any other.
    pub fn speaks_to_cloud(&self) -> bool {
        self.cloud_speech.unwrap_or(!self.bound())
    }

    /// Whether the agent is quiet: it never claims its owner's attention by itself (the
    /// kernel's one definition). Asked wherever a record of either kind, an agent of the roster
    /// or a janitor, can appear: its row in the snapshot, and what its turn tells.
    pub fn is_quiet(&self) -> bool {
        clarp_kernel::roster::quiet(self.is_janitor) || self.is_oracle_internal
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// What the user changes about an agent after it is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Amend {
    /// Whether what it says pages the user.
    Mute(bool),
    /// Snooze this chat across every app until an epoch-ms deadline, or clear it (`None`).
    Snooze(Option<i64>),
    /// Whether it is woken by the heartbeat.
    Heartbeat(bool),
    /// Its name as a person reads it, as [`roster::display_name`] keeps one. Its session
    /// name and its id stay: everything that names the agent goes on naming it.
    Rename(String),
    /// Put away, or taken out again, by the Host itself.
    Archive(bool),
    /// Put away, or taken out again, by whom it says.
    ArchiveBy(bool, ArchivedBy),
    /// Which model its next turn runs with, and how much effort. `None` leaves one as it
    /// is; an empty text is the tool's own choice.
    Tune {
        model: Option<String>,
        effort: Option<String>,
    },
    /// The MCP server names this agent's next turn may use.
    McpServers(Vec<String>),
    /// The Codex or Antigravity home and provider it is bound to (all empty: none), and whether
    /// what it says may be spoken by a speech provider in the cloud (`None`: as its kind has it).
    /// Whoever asks has checked them; its next turn runs with them.
    Provider {
        codex_home: String,
        codex_provider: String,
        agy_home: String,
        agy_provider: String,
        cloud_speech: Option<bool>,
    },
    /// The agents the owner lets read its words while it is bound (by id, each once).
    Readers(Vec<String>),
    /// The tool it runs on: for a member that has no conversation with the tool it had.
    /// Whoever asks has seen to that.
    Tool(String),
    /// The tool it goes on with, with the model and the effort it runs there: its log has
    /// the change already, and its conversation was carried ([`crate::agent_transit`]).
    ToolChanged {
        backend: String,
        model: String,
        effort: String,
    },
    /// The journal has changed the Antigravity transport. Preserve the
    /// model and effort the owner last chose while that transfer was waiting.
    RetiredAgy,
    /// The voices it was given, as they are stored: one for each engine it has one for.
    Voice {
        provider: String,
        voice: String,
        target_id: String,
        by_agent: Option<String>,
    },
    /// How much it says while it works, from 0 to 3.
    Narration(i64),
    /// Whether it is a janitor: an agent is made one, and a janitor is let go.
    Janitor(bool),
    /// The portraits it keeps, and the picture it wears among them when that changes.
    Portraits {
        kept: Vec<Portrait>,
        worn: Option<String>,
    },
    /// The contact it is given (`POST /agent-assign`): the persona of that name, whose
    /// voices, way of speaking, symbol and picture it takes on in place of its own, none
    /// where the persona has none (`contact_assignment.assign_contact`). Its conversation
    /// stays. Not told as a new name: whoever assigns it tells the apps.
    Contact(String, VoiceCatalogue),
    /// The contact `POST /agent-assign` gives it with `auto`, chosen in this turn: its own
    /// where it is in its pool, else the pool's first, else one minted for it (`fetched`: the
    /// voices of Cartesia's this Host has listed, what a minted contact's is picked from first).
    ContactAuto(VoiceCatalogue),
    /// Updates the contact's active `conversation_id` when rotating to a new or restored session.
    ConversationId(String),
}

/// Why an agent was not changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotAmended {
    /// The Host has no such agent.
    Unknown,
    /// Another agent has the name.
    Occupied { owner: String, session: String },
    /// No contact could be minted for it.
    NoContact,
}

/// An agent as a change left it. `taken` is done when the agent's own thread has it.
struct Amended {
    record: AgentRecord,
    taken: oneshot::Receiver<()>,
}

/// Why an agent was not made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotMade {
    /// The request cannot be met, and this says why.
    Refused(String),
    /// Another agent has the name.
    Occupied { owner: String, session: String },
    /// Refused in the Python Host's words: the status, its word for the reason, and why.
    Told(Told),
}

/// A refusal in the Python Host's words: a status, its word for the reason, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl Told {
    pub(crate) fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

impl From<Told> for NotMade {
    fn from(told: Told) -> Self {
        Self::Told(told)
    }
}

impl From<String> for NotMade {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}

/// An agent of the fleet: who it is and the way to its thread.
pub struct Member {
    pub record: AgentRecord,
    pub agent: AgentHandle,
}

impl Member {
    /// The helper state it is shown in, to the apps and to agents alike: the stored one, read
    /// as a turn of its runs or not ([`helpers::shown_state`]).
    pub(crate) fn shown_helper_state(&self) -> Option<&str> {
        let in_turn = self.agent.view().status.live.is_some();
        helpers::shown_state(self.record.helper_state.as_deref(), in_turn)
    }
}

/// The agents with a helper at work below them, at any depth (issue 936), counted in one walk
/// over the roster. A helper among them is shown `running` whatever its own state says, until
/// the last helper at work below it stops. A helper that is put away lifts nobody by its own
/// work ([`AboveWork::seeds`]); one at work below it still lifts every maker above, through it.
/// Cloned, it is the same walk: one is made for a list or an event and handed on.
#[derive(Clone)]
pub(crate) struct AboveWork(Arc<HashSet<String>>);

impl AboveWork {
    pub(crate) fn of(directory: &Directory) -> Self {
        let lines: Vec<helpers::Line<'_>> = directory
            .members
            .iter()
            .map(|member| helpers::Line {
                agent_id: &member.record.agent_id,
                parent: member.record.parent_agent_id.as_deref(),
                works: Self::seeds(member),
            })
            .collect();
        let above = helpers::above_work(&lines);
        Self(Arc::new(above.into_iter().map(str::to_owned).collect()))
    }

    /// Whether the agent's own work lifts the makers above it: a helper at work by itself
    /// ([`AboveWork::at_work`]), not put away.
    pub(crate) fn seeds(member: &Member) -> bool {
        member.record.archived_at_ms.is_none() && Self::at_work(member)
    }

    /// Whether a helper works by itself: it reads `running` by its own state, or a turn of its
    /// runs now whatever its own state says (a helper that was accepted or ended unreported and
    /// was given more work). Its own state reads as it is; its makers count it as working.
    pub(crate) fn at_work(member: &Member) -> bool {
        member.shown_helper_state() == Some("running")
            || (member.record.is_helper() && member.agent.view().status.live.is_some())
    }

    /// Whether its maker counts it among the helpers at work: it works by itself, or a helper
    /// below it does.
    pub(crate) fn works(&self, member: &Member) -> bool {
        Self::at_work(member) || self.helper_state(member) == Some("running")
    }

    /// The helper state the agent is shown in, to the apps and to agents alike: its own
    /// ([`Member::shown_helper_state`]), or `running` while a helper below it works.
    pub(crate) fn helper_state<'a>(&self, member: &'a Member) -> Option<&'a str> {
        let below = self.0.contains(&member.record.agent_id);
        helpers::shown_above(member.shown_helper_state(), below)
    }

    /// Whether it is shown `running` only for a helper below it: it is not at work itself.
    pub(crate) fn only_below(&self, member: &Member) -> bool {
        !Self::at_work(member) && self.helper_state(member) == Some("running")
    }
}

pub(crate) struct Adopted {
    pub member: Arc<Member>,
    pub cwd_created: bool,
}

#[derive(Default)]
pub(crate) struct DirectoryIndex {
    member_by_session: HashMap<String, usize>,
    member_by_id: HashMap<String, usize>,
    janitor_by_session: HashMap<String, usize>,
    janitor_by_id: HashMap<String, usize>,
}

impl DirectoryIndex {
    fn build(members: &[Arc<Member>], janitors: &[Arc<Member>]) -> Self {
        let mut member_by_session = HashMap::with_capacity(members.len());
        let mut member_by_id = HashMap::with_capacity(members.len());
        for (idx, member) in members.iter().enumerate() {
            member_by_session
                .entry(member.record.session.clone())
                .or_insert(idx);
            member_by_id
                .entry(member.record.agent_id.clone())
                .or_insert(idx);
        }
        let mut janitor_by_session = HashMap::with_capacity(janitors.len());
        let mut janitor_by_id = HashMap::with_capacity(janitors.len());
        for (idx, member) in janitors.iter().enumerate() {
            janitor_by_session
                .entry(member.record.session.clone())
                .or_insert(idx);
            janitor_by_id
                .entry(member.record.agent_id.clone())
                .or_insert(idx);
        }
        Self {
            member_by_session,
            member_by_id,
            janitor_by_session,
            janitor_by_id,
        }
    }
}

/// The fleet as a whole, as it was when it last changed.
#[derive(Default)]
pub struct Directory {
    pub launch_usage: Arc<Ledger>,
    pub cwd_owners: Arc<Owners>,
    /// The agents of the roster: everyone a person can speak to.
    pub members: Vec<Arc<Member>>,
    /// The janitors: members of the fleet with a job of maintenance, apart from the roster.
    /// Nothing that goes through the agents meets them; who means one asks for it.
    pub janitors: Vec<Arc<Member>>,
    /// The anonymous system-owned internal Oracle primary agent, apart from both the roster
    /// and janitors. Never exposed in user-facing rosters, chat lists, or contacts.
    pub oracle_internal: Option<Arc<Member>>,
    /// The agent that is open, by id.
    pub focus: Option<String>,
    /// The paired devices that may speak, by the digest of their token.
    pub devices: HashMap<String, Arc<Device>>,
    /// The devices that are told of finished turns: who gets a push.
    pub push: Arc<PushBook>,
    /// The other Hosts this one may write to, by name.
    pub(crate) legacy_peers: Arc<BTreeMap<String, Peer>>,
    /// The settings the owner makes from an app, each a text under its key
    /// (`transcription.agent_engines`), as the Python Host keeps them.
    pub settings: Arc<BTreeMap<String, String>>,
    pub(crate) coordination: crate::hidden_coordination::Roster,
    /// The personas the owner made, and how he made built-in ones look.
    pub personas: Arc<Book>,
    /// The agents that were removed, by id: the name and the session each had last. A row an
    /// agent wrote, or that answers one, still names it by them, as the Python Host's roster
    /// keeps a removed agent's row.
    pub gone: Arc<BTreeMap<String, (String, String)>>,
    pub(crate) index: OnceLock<DirectoryIndex>,
}

/// How a launch without an explicit name chooses one in the fleet's registration turn.
#[derive(Debug, Clone)]
pub enum ContactAsked {
    Pool { mint: bool },
    Anonymous,
}

/// What an app says of a persona it makes or changes.
#[derive(Debug, Clone, Default)]
pub struct PersonaSaid {
    pub name: String,
    pub voice_id: String,
    pub base_voice_id: Option<String>,
    pub avatar_symbol: String,
    pub personality: String,
    /// The picture it is given, in base64. Empty: none.
    pub picture: String,
}

/// What a janitor's row says it is, where an agent's says `agent` and a helper's `helper`.
const JANITOR: &str = "janitor";
/// What the anonymous internal Oracle primary agent's row says it is.
const ORACLE_INTERNAL_ROLE: &str = "oracle_internal";
/// Focused system/personality instruction for Oracle's anonymous internal coordinator & investigator.
const ORACLE_INTERNAL_PERSONALITY: &str = "You are Oracle's anonymous internal coordinator and \
    investigator. Read files, run tools, investigate requests directly, and coordinate or \
    delegate to other Clarp agents using clarp-sessions and clarp-agent-communication when \
    another agent owns the topic or can help. Keep answers concise and verified for voice relay; \
    never expose an internal session name.";

type PartitionedMembers = (Vec<Arc<Member>>, Vec<Arc<Member>>, Option<Arc<Member>>);

/// The members of the fleet as the roster, the janitors, and the internal Oracle primary apart
/// from both.
fn apart(members: &[Arc<Member>]) -> PartitionedMembers {
    let mut roster = Vec::new();
    let mut janitors = Vec::new();
    let mut oracle_internal = None;
    for member in members {
        if member.record.is_oracle_internal {
            oracle_internal = Some(member.clone());
        } else if member.record.is_janitor {
            janitors.push(member.clone());
        } else {
            roster.push(member.clone());
        }
    }
    (roster, janitors, oracle_internal)
}

/// A janitor that is made as one: who it is, and where it works.
#[derive(Debug, Clone, Default)]
pub struct JanitorSeed {
    /// Its id, for one of the Host's own: the same on every Host. `None`: one is drawn.
    pub agent_id: Option<String>,
    pub session: String,
    pub persona: String,
    pub backend: String,
    pub cwd: String,
    pub model: String,
    pub effort: String,
}

/// What was left with the Host of one kind: each key with what is under it.
pub type Left = Vec<(String, Vec<u8>)>;

/// The table of a kind of thing that is left with the Host (`FleetHandle::keep`): one of its
/// own, apart from every table the fleet keeps for itself.
pub fn shelf(kind: &str) -> String {
    format!("kept.{kind}")
}

fn voice_or_contact(requested: String, contact: Option<&serde_json::Value>) -> String {
    if clarp_kernel::said::has_voice(Some(&requested)) {
        return requested;
    }
    let stored = contact.and_then(|row| row["voice_id"].as_str());
    if clarp_kernel::said::has_voice(stored) {
        return stored.unwrap_or_default().to_owned();
    }
    if requested.is_empty() {
        "{}".into()
    } else {
        requested
    }
}

fn creation_picture(base64: &str) -> Result<Option<(Vec<u8>, String)>, NotMade> {
    personas::picture(base64).map_err(|why| {
        let why = match why {
            personas::AVATAR_TOO_LARGE => "avatar is too large".to_string(),
            personas::NO_PICTURE => creation_picture_error(base64),
            other => other.to_string(),
        };
        Told::new(400, "invalid avatar", why).into()
    })
}

// The creation route returns the reference interpreter's strict base64 errors.
// Successful input and the byte limit still go through the shared picture reader.
fn creation_picture_error(encoded: &str) -> String {
    if !encoded.is_ascii() {
        return "string argument should contain only ASCII characters".into();
    }
    let mut digits = 0;
    let mut padding = 0;
    for (at, byte) in encoded.bytes().enumerate() {
        let quartet = digits % 4;
        if byte == b'=' {
            if at == 0 {
                return "Leading padding not allowed".into();
            }
            if quartet == 1 {
                break;
            }
            padding += 1;
            if quartet == 0 || quartet + padding > 4 {
                return "Excess padding not allowed".into();
            }
        } else {
            if !byte.is_ascii_alphanumeric() && !matches!(byte, b'+' | b'/') {
                return "Only base64 data is allowed".into();
            }
            if padding != 0 {
                return if quartet + padding == 4 {
                    "Excess data after padding".into()
                } else {
                    "Discontinuous padding not allowed".into()
                };
            }
            digits += 1;
        }
    }
    if digits % 4 == 1 {
        return format!(
            "Invalid base64-encoded string: number of data characters ({digits}) cannot be 1 more than a multiple of 4"
        );
    }
    "Incorrect padding".into()
}

/// The name a persona's or an agent's own picture is kept under, by its digest. The Python
/// Host keeps each as a JPEG file, whatever is in it, and hands it out as one.
pub fn picture_name(digest: &str) -> String {
    format!("{digest}.jpg")
}

impl Directory {
    fn index(&self) -> &DirectoryIndex {
        self.index
            .get_or_init(|| DirectoryIndex::build(&self.members, &self.janitors))
    }

    /// A setting's text, when it is set.
    pub fn setting(&self, key: &str) -> Option<&str> {
        self.settings.get(key).map(String::as_str)
    }

    pub fn by_session(&self, session: &str) -> Option<&Arc<Member>> {
        self.index()
            .member_by_session
            .get(session)
            .and_then(|&idx| self.members.get(idx))
    }

    /// An agent or janitor matching this exact session name (roster before janitors).
    pub(crate) fn by_session_any(&self, session: &str) -> Option<&Arc<Member>> {
        self.by_session(session).or_else(|| {
            self.index()
                .janitor_by_session
                .get(session)
                .and_then(|&idx| self.janitors.get(idx))
        })
    }

    /// The agent a request names, by its session name or by its id.
    pub fn named(&self, key: &str) -> Option<&Arc<Member>> {
        self.by_session(key).or_else(|| {
            self.index()
                .member_by_id
                .get(key)
                .and_then(|&idx| self.members.get(idx))
        })
    }

    /// The janitor a request names, by its session name or by its id.
    pub fn janitor(&self, key: &str) -> Option<&Arc<Member>> {
        let index = self.index();
        index
            .janitor_by_session
            .get(key)
            .or_else(|| index.janitor_by_id.get(key))
            .and_then(|&idx| self.janitors.get(idx))
    }

    /// The agent or the janitor a request names: for what is read of either.
    pub fn anyone(&self, key: &str) -> Option<&Arc<Member>> {
        self.named(key).or_else(|| self.janitor(key))
    }

    /// The anonymous internal Oracle primary agent, when provisioned.
    pub fn oracle_internal(&self) -> Option<&Arc<Member>> {
        self.oracle_internal.as_ref()
    }

    /// The anonymous internal Oracle primary agent if `key` matches its session or agent id.
    pub fn oracle_internal_named(&self, key: &str) -> Option<&Arc<Member>> {
        self.oracle_internal
            .as_ref()
            .filter(|member| member.record.session == key || member.record.agent_id == key)
    }

    /// Every member managed by the fleet: roster agents, janitors, and the internal Oracle agent.
    pub(crate) fn all(&self) -> impl Iterator<Item = &Arc<Member>> {
        self.members
            .iter()
            .chain(&self.janitors)
            .chain(self.oracle_internal.iter())
    }

    /// The name and the session of the agent of this id as the roster has them now, also of
    /// one that was removed: what a row that names another agent shows of it when it is read.
    /// By its id alone, as the Python Host joins its roster.
    pub fn shown_as(&self, agent_id: &str) -> Option<(String, String)> {
        match self.by_id(agent_id) {
            Some(member) => Some((member.record.persona.clone(), member.record.session.clone())),
            None => self.gone.get(agent_id).cloned(),
        }
    }

    /// A current agent, janitor, or internal Oracle agent, by id without a session lookup or
    /// tombstone fallback.
    pub(crate) fn by_id(&self, agent_id: &str) -> Option<&Member> {
        let index = self.index();
        index
            .member_by_id
            .get(agent_id)
            .and_then(|&idx| self.members.get(idx))
            .or_else(|| {
                index
                    .janitor_by_id
                    .get(agent_id)
                    .and_then(|&idx| self.janitors.get(idx))
            })
            .or_else(|| {
                self.oracle_internal
                    .as_ref()
                    .filter(|member| member.record.agent_id == agent_id)
            })
            .map(Arc::as_ref)
    }

    /// The device that presents this token, when it is paired and not revoked.
    pub fn device(&self, token: &str) -> Option<&Arc<Device>> {
        if !pairing::looks_like_a_token(token) {
            return None;
        }
        self.devices.get(&pairing::digest(token))
    }

    /// Whether pushes may go to a row this owner has: a row nobody owns keeps its pushes,
    /// a paired device's only while the device is paired with full scope. A revoked phone
    /// is not shown what agents say.
    pub fn can_receive(&self, owner: &str) -> bool {
        can_receive(&self.devices, owner)
    }
}

fn can_receive(devices: &HashMap<String, Arc<Device>>, owner: &str) -> bool {
    !owner.starts_with("device_")
        || devices
            .values()
            .any(|device| device.device_id == owner && device.scope == Scope::Full)
}

/// Another Host this one may write to: where it is, and the token it takes. The owner names
/// it; an agent then writes to an agent there by that name (`clarp-admin prompt --server`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Peer {
    pub url: String,
    pub token: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_id: String,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Peer")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

fn enabled() -> bool {
    true
}

/// A registration of a push token, as a device asked for it.
#[derive(Debug, Clone, Default)]
pub struct PushRegistration {
    pub token: String,
    pub session: String,
    pub environment: String,
    pub platform: String,
    pub base_url: String,
    pub push_grant: String,
    /// The paired device that asks, with full scope. Empty: someone else.
    pub owner: String,
    pub provider: String,
    /// The ways an Android phone says it can hold a ring's conversation.
    pub modes: Vec<String>,
}

/// What became of a push to a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    /// It went out.
    Sent,
    /// The push service said the token is dead.
    Dead,
    /// The phone took its leave to push back.
    GrantRevoked,
}

/// What every agent of a Host is given.
pub struct Works {
    pub teams: Option<Arc<clarp_teams::Desk>>,
    pub runtime: tokio::runtime::Handle,
    pub opening_gate: crate::calls::opening_launch::Gate,
    pub config: Arc<Config>,
    pub engine: Arc<dyn LogEngine>,
    pub codecs: CodecSet,
    pub launcher: Arc<Launcher>,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub hub: Arc<Hub>,
    /// The numbers for changes the whole Host counts in one row.
    pub revisions: Arc<Revisions>,
    /// What every turn's tool is told: where the agent's own tools find this Host.
    pub tool_env: Vec<(String, String)>,
    /// The way to the phones that are not listening.
    pub pusher: Pusher,
    /// Where whole files are kept: what agents publish, and the pages of their reports.
    pub blobs: Arc<dyn Blobs>,
    pub portrait_hints: Option<crate::media_created::Announcer>,
    /// The way to the one that speaks.
    pub speaks: crate::voice::Speaks,
    /// What the tools of this Host's agents are told, by what holds when one is asked.
    pub telling: crate::telling::Telling,
    /// The way to the tally of what turns used.
    pub tally: crate::usage::Tally,
    /// What signs the token each turn is given, which tells whose turn calls.
    pub turns: Arc<crate::turn_identity::Signer>,
    /// The pools of the tools' accounts, where this Host runs the owner's selectors itself:
    /// one for each tool that has a selector.
    pub pools: Vec<Arc<crate::pool::Service>>,
    /// Where what the Host could not keep is said.
    pub log: crate::unkept::Log,
    /// What could not be read of what the Host keeps, by its kind and key (`kept.rs`).
    pub left_out: Arc<crate::kept::LeftOut>,
}

enum Ask {
    AppendVoice {
        rows: Vec<serde_json::Value>,
        answer: Option<Answer<usize>>,
    },

    DelegationMismatch(delegations::Mismatch),
    GoalDelegation {
        request: delegations::Request,
        answer: Answer<Result<serde_json::Value, crate::edge::ApiError>>,
    },
    /// The inner error is a refusal: the request cannot be met, and says why.
    Create {
        request: CreateAgentRequest,
        forked: Option<String>,
        /// The contact the request asked for in place of a name of its own, chosen in this
        /// turn ([`ContactAsked`]).
        contact: Option<ContactAsked>,
        catalogue: VoiceCatalogue,
        answer: Answer<Result<AgentRecord, NotMade>>,
    },
    /// An agent is started again in place. `dry`: only what would be is answered.
    StartAgain {
        replaces: String,
        request: CreateAgentRequest,
        dry: bool,
        answer: Answer<Result<AgentRecord, NotMade>>,
    },
    /// The user changes something about an agent. `of_any`: the change is the janitors'
    /// own, and may be of a janitor.
    Amend {
        key: String,
        change: Amend,
        of_any: bool,
        answer: Answer<Result<Amended, NotAmended>>,
    },
    /// A janitor is made as one: one of the Host's own, or one its owner asks for.
    MakeJanitor {
        seed: JanitorSeed,
        answer: Answer<Result<AgentRecord, NotMade>>,
    },
    /// Lazily provision or synchronize the anonymous internal Oracle primary agent.
    EnsureOracleInternal {
        backend: String,
        model: String,
        effort: String,
        answer: Answer<Result<Amended, NotMade>>,
    },
    /// A helper is marked done, failed or working again: by `by`, an agent, or by the
    /// user when nobody is named.
    Mark {
        key: String,
        state: String,
        by: String,
        answer: Answer<Result<String, Told>>,
    },
    /// A helper was explicitly stopped via `/stop`: if it is now idle, move it out of
    /// `running` into `ended-unreported` immediately.
    HelperStopped {
        agent_id: String,
        answer: Answer<Option<String>>,
    },
    /// An agent wrote to another: a helper that writes to the agent that made it has
    /// reported, and one that is written to by it has more work.
    Noted {
        sender: String,
        target: String,
        answer: Answer<()>,
    },
    /// An agent that comes from another Host, as it was known there.
    Adopt {
        record: AgentRecord,
        answer: Answer<Result<Adopted, String>>,
    },
    StoredAgent {
        id: String,
        answer: Answer<Option<AgentRecord>>,
    },
    PastLedger {
        plan: String,
        after: i64,
        limit: usize,
        answer: Answer<(Vec<clarp_kernel::goals::ledger::Event>, bool)>,
    },
    Remove {
        session: String,
        answer: Answer<bool>,
    },
    Select {
        session: String,
        /// Tell the clients. A message to an agent opens it without a word.
        announce: bool,
        answer: Answer<Option<AgentRecord>>,
    },
    Issue {
        device_name: String,
        scope: Scope,
        ttl_seconds: i64,
        answer: Answer<Result<Issued, String>>,
    },
    Exchange {
        code: String,
        device_name: String,
        answer: Answer<Result<Paired, String>>,
    },
    Revoke {
        device_id: String,
        answer: Answer<bool>,
    },
    PairedDeviceHistory {
        answer: Answer<Vec<Device>>,
    },
    /// An agent registers a background job under an id. The inner error is the agent that
    /// or computer that has the id already.
    ComputerJobs {
        answer: Answer<Vec<Job>>,
    },
    ComputerJob {
        id: String,
        answer: Answer<Option<ComputerJob>>,
    },
    WatchComputerJob {
        id: String,
        generation: u64,
        answer: Answer<Option<watch::Receiver<bool>>>,
    },
    ChangeComputerJob {
        command: JobCommand,
        writes: Vec<clarp_ports::kv::Write>,
        answer: Answer<Result<JobChange, ComputerJobRefusal>>,
    },
    ClaimJob {
        job_id: String,
        agent_id: String,
        answer: Answer<Result<(), JobOwner>>,
    },
    JobOwner {
        job_id: String,
        answer: Answer<Option<String>>,
    },
    /// A device registers the token its push service gave it. The inner error is why not.
    PushRegister {
        registration: PushRegistration,
        answer: Answer<Result<(), devices::Refused>>,
    },
    /// Stops pushes to live rows: by token, by owner, or a token of one owner only.
    /// Answers how many rows it stopped.
    PushDisable {
        token: String,
        owner: String,
        only_owner: Option<String>,
        answer: Answer<Result<usize, devices::Refused>>,
    },
    /// What became of a push to a token. Nobody waits for it.
    Pushed {
        token: String,
        outcome: Pushed,
    },
    /// The owner sets settings. The inner error is a store that failed, or a key that is
    /// no setting's.
    Set {
        settings: Vec<(String, String)>,
        answer: Answer<Result<(), Unavailable>>,
    },
    VoiceMigration {
        view: Box<clarp_kernel::voice_profile::HostView>,
        mode: VoiceMigration,
        answer: Answer<Result<Result<serde_json::Value, String>, Unavailable>>,
    },
    SetCoordination {
        chat: Option<(String, String)>,
        choice: Option<clarp_kernel::hidden_coordination::Visibility>,
        answer: Answer<clarp_kernel::hidden_coordination::Visibility>,
    },
    SetChatView {
        agent: String,
        session: String,
        view: clarp_kernel::chat_view::View,
        answer: Answer<bool>,
    },
    /// Something small is left with the Host under a key, in the table of its kind, or
    /// taken away (`None`).
    Keep {
        kind: &'static str,
        key: String,
        value: Option<Vec<u8>>,
        answer: Answer<Result<(), Unavailable>>,
    },
    KeepTogether {
        writes: Vec<clarp_ports::kv::Write>,
        answer: Answer<Result<(), Unavailable>>,
    },
    OpeningAudio {
        agent: String,
        turn: u64,
        answer: Answer<Result<Option<Vec<u8>>, Unavailable>>,
    },
    /// What was left of a kind: under one key, or all of it, ordered by key.
    Kept {
        kind: &'static str,
        key: Option<String>,
        answer: Answer<Result<Left, Unavailable>>,
    },
    /// One record of a kind, judged as it is read (`kept::judged`).
    Judged {
        kind: &'static str,
        key: String,
        answer: Answer<Result<crate::kept::Found, Unavailable>>,
    },
    /// A whole kind, each record judged as it is read (`kept::listed_as`), as the desk's type.
    Listed {
        kind: &'static str,
        as_type: Option<fn(&[u8]) -> bool>,
        answer: Answer<Result<crate::kept::Listed, Unavailable>>,
    },
    /// The owner makes a persona (`original` is `None`) or changes the one of that name.
    /// `fetched` are the voices of Cartesia's this Host has listed: what a voice is picked
    /// from first. The inner error is why not, in words for the app.
    PersonaWrite {
        original: Option<String>,
        said: PersonaSaid,
        fetched: VoiceCatalogue,
        /// Whether the apps are told the personas changed: not for a contact minted for an
        /// agent, of which the Python Host tells them nothing.
        announce: bool,
        answer: Answer<Result<serde_json::Value, String>>,
    },
    /// A picture made for a contact (`persona_avatar_generation.generate_for_persona`): kept
    /// on it where it still has neither picture nor symbol, and on the agents that go by it
    /// with none of their own. Answers its name where it was kept.
    PictureMade {
        persona_id: String,
        picture: Vec<u8>,
        answer: Answer<Option<String>>,
    },
    PortraitStatus {
        id: String,
        answer: Answer<(Option<ComputerJob>, u32)>,
    },
    BeginPortraits {
        agent: String,
        answer: Answer<portrait_jobs::Admission>,
    },
    AcceptPortraits {
        id: String,
        generation: u64,
        publication: Box<portrait_jobs::Publication>,
        bytes: [Vec<u8>; 2],
        answer: Answer<bool>,
    },
    /// The owner removes a persona of his own that no chat uses.
    PersonaRemove {
        name: String,
        answer: Answer<PersonaRemoval>,
    },
    /// Periodic off-boot storage maintenance (WAL truncation checkpoint, incremental vacuum,
    /// and `PRAGMA shrink_memory`) for `fleet.db`.
    Maintain {
        answer: Answer<()>,
    },
}

impl Ask {
    /// The name of the request, for the journal line of one that held the thread long.
    fn kind(&self) -> &'static str {
        match self {
            Self::AppendVoice { .. } => "AppendVoice",
            Self::DelegationMismatch(..) => "DelegationMismatch",
            Self::GoalDelegation { .. } => "GoalDelegation",
            Self::Create { .. } => "Create",
            Self::StartAgain { .. } => "StartAgain",
            Self::Amend { .. } => "Amend",
            Self::MakeJanitor { .. } => "MakeJanitor",
            Self::EnsureOracleInternal { .. } => "EnsureOracleInternal",
            Self::Mark { .. } => "Mark",
            Self::HelperStopped { .. } => "HelperStopped",
            Self::Noted { .. } => "Noted",
            Self::Adopt { .. } => "Adopt",
            Self::StoredAgent { .. } => "StoredAgent",
            Self::PastLedger { .. } => "PastLedger",
            Self::Remove { .. } => "Remove",
            Self::Select { .. } => "Select",
            Self::Issue { .. } => "Issue",
            Self::Exchange { .. } => "Exchange",
            Self::Revoke { .. } => "Revoke",
            Self::PairedDeviceHistory { .. } => "PairedDeviceHistory",
            Self::ComputerJobs { .. } => "ComputerJobs",
            Self::ComputerJob { .. } => "ComputerJob",
            Self::WatchComputerJob { .. } => "WatchComputerJob",
            Self::ChangeComputerJob { .. } => "ChangeComputerJob",
            Self::ClaimJob { .. } => "ClaimJob",
            Self::JobOwner { .. } => "JobOwner",
            Self::PushRegister { .. } => "PushRegister",
            Self::PushDisable { .. } => "PushDisable",
            Self::Pushed { .. } => "Pushed",
            Self::Set { .. } => "Set",
            Self::VoiceMigration { .. } => "VoiceMigration",
            Self::SetCoordination { .. } => "SetCoordination",
            Self::SetChatView { .. } => "SetChatView",
            Self::Keep { .. } => "Keep",
            Self::KeepTogether { .. } => "KeepTogether",
            Self::OpeningAudio { .. } => "OpeningAudio",
            Self::Kept { .. } => "Kept",
            Self::Judged { .. } => "Judged",
            Self::Listed { .. } => "Listed",
            Self::PersonaWrite { .. } => "PersonaWrite",
            Self::PictureMade { .. } => "PictureMade",
            Self::PortraitStatus { .. } => "PortraitStatus",
            Self::BeginPortraits { .. } => "BeginPortraits",
            Self::AcceptPortraits { .. } => "AcceptPortraits",
            Self::PersonaRemove { .. } => "PersonaRemove",
            Self::Maintain { .. } => "Maintain",
        }
    }
}

pub(crate) enum PersonaRemoval {
    Removed,
    Missing,
    InUse,
}

#[derive(Default)]
struct FleetEpochs {
    directory: AtomicU64,
    computer_jobs: AtomicU64,
    kept: AtomicU64,
    janitors_kept: AtomicU64,
}

/// The way to the fleet's thread, and the fleet as anyone may read it.
#[derive(Clone)]
pub struct FleetHandle {
    pub(crate) delegation_view: delegations::Rejoin,
    pub(crate) peer_snapshot: Arc<tokio::sync::Mutex<crate::peers::SnapshotCache>>,
    tx: Arc<mpsc::Sender<Ask>>,
    directory: Arc<watch::Receiver<Arc<Directory>>>,
    epochs: Arc<FleetEpochs>,
    log: crate::unkept::Log,
    left_out: Arc<crate::kept::LeftOut>,
}

impl FleetHandle {
    pub async fn append_voice(&self, rows: Vec<serde_json::Value>) -> Result<usize, Unavailable> {
        self.ask(|answer| Ask::AppendVoice {
            rows,
            answer: Some(answer),
        })
        .await
    }

    pub fn record_voice(&self, row: serde_json::Value) {
        if self
            .tx
            .send(Ask::AppendVoice {
                rows: vec![row],
                answer: None,
            })
            .is_err()
        {
            self.unkept("voice-events", "the fleet is closed");
        }
    }

    /// What could not be read of what the Host keeps.
    pub fn left_out(&self) -> &crate::kept::LeftOut {
        &self.left_out
    }

    /// The fleet as it is now.
    pub fn directory(&self) -> Arc<Directory> {
        self.directory.borrow().clone()
    }

    /// Monotonic epoch bumped whenever the published `Directory` changes.
    pub(crate) fn directory_epoch(&self) -> u64 {
        self.epochs.directory.load(Ordering::Acquire)
    }

    /// Monotonic epoch bumped whenever computer jobs (such as contact portrait runs) change.
    pub(crate) fn computer_jobs_epoch(&self) -> u64 {
        self.epochs.computer_jobs.load(Ordering::Acquire)
    }

    /// Monotonic epoch bumped whenever any persistent `kept.*` shelf record mutates.
    pub(crate) fn kept_epoch(&self) -> u64 {
        self.epochs.kept.load(Ordering::Acquire)
    }

    /// Monotonic epoch bumped whenever janitor configuration shelves (`kept.janitors`) mutate.
    pub(crate) fn janitors_kept_epoch(&self) -> u64 {
        self.epochs.janitors_kept.load(Ordering::Acquire)
    }

    async fn ask<T>(&self, make: impl FnOnce(Answer<T>) -> Ask) -> Result<T, Unavailable> {
        let (answer, reply) = oneshot::channel();
        self.tx
            .send(make(answer))
            .map_err(|_| Unavailable::new("the fleet is closed".to_string()))?;
        reply
            .await
            .map_err(|_| Unavailable::new("the fleet did not answer".to_string()))?
    }

    /// Runs bounded storage maintenance (WAL truncation checkpoint, incremental vacuum,
    /// and `PRAGMA shrink_memory`) on `fleet.db` via the fleet writer thread.
    pub async fn maintain(&self) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Maintain { answer }).await
    }

    /// Adds an agent. The inner error says why the request cannot be met.
    pub async fn create(
        &self,
        request: CreateAgentRequest,
    ) -> Result<Result<AgentRecord, NotMade>, Unavailable> {
        self.create_as(request, None).await
    }

    /// Makes an agent. `forked`: it begins with a copy of a session its tool kept, made
    /// for it under this name, and the apps are told of it as of a fork. Its conversation
    /// goes by the copy's name, as a new agent's goes by the name its tool's session will
    /// have: the copy is new, and nobody else ever read a conversation of that name.
    pub async fn create_as(
        &self,
        request: CreateAgentRequest,
        forked: Option<String>,
    ) -> Result<Result<AgentRecord, NotMade>, Unavailable> {
        self.create_contacted(request, forked, None, VoiceCatalogue::default())
            .await
    }

    /// Makes an agent as [`Self::create_as`] does, as the contact it asked for where it asked
    /// for one: chosen in the turn that registers it, so that launches at once never take the
    /// same contact (`agent_lifecycle.create` holds its lock across the pool, the mint and the
    /// registration). A contact minted for it is written before the agent: a launch that then
    /// fails leaves it, a persona nobody wears, as the Python Host leaves it.
    pub async fn create_contacted(
        &self,
        request: CreateAgentRequest,
        forked: Option<String>,
        contact: Option<ContactAsked>,
        catalogue: VoiceCatalogue,
    ) -> Result<Result<AgentRecord, NotMade>, Unavailable> {
        self.ask(|answer| Ask::Create {
            request,
            forked,
            contact,
            catalogue,
            answer,
        })
        .await
    }

    /// Starts an agent again in place: the same agent under the same session name, as the
    /// request says it is to be from now on (its name, its tool, where it works, its model
    /// and effort, its voice; what the request leaves out stays), with a conversation of a
    /// new name. `dry`: nothing is changed, and the answer is what would be. The inner error
    /// says why not. The agent's own log is told by whoever asks ([`AgentHandle::start_again`]).
    pub async fn start_again(
        &self,
        replaces: String,
        request: CreateAgentRequest,
        dry: bool,
    ) -> Result<Result<AgentRecord, NotMade>, Unavailable> {
        self.ask(|answer| Ask::StartAgain {
            replaces,
            request,
            dry,
            answer,
        })
        .await
    }

    /// Makes a janitor as one: a member of the fleet that is no agent of the roster. It has
    /// no voice and nobody is told that a chat is ready. The inner error says why not.
    pub async fn make_janitor(
        &self,
        seed: JanitorSeed,
    ) -> Result<Result<AgentRecord, NotMade>, Unavailable> {
        self.ask(|answer| Ask::MakeJanitor { seed, answer }).await
    }

    /// Lazily provisions the anonymous internal Oracle primary agent (`oracle-internal`) or
    /// synchronizes its backend, model, and effort if it already exists.
    pub async fn ensure_oracle_internal(
        &self,
        backend: String,
        model: String,
        effort: String,
    ) -> Result<Result<AgentRecord, NotMade>, Unavailable> {
        let ensured = self
            .ask(|answer| Ask::EnsureOracleInternal {
                backend,
                model,
                effort,
                answer,
            })
            .await?;
        Ok(match ensured {
            Ok(Amended { record, taken }) => {
                let _ = taken.await;
                Ok(record)
            }
            Err(why) => Err(why),
        })
    }

    /// Changes something about the agent a request names, by its session name or its id.
    /// Answers the agent as it then is, when its own thread has the change too: what the
    /// agent says next, it says as what it now is.
    pub async fn amend(
        &self,
        key: String,
        change: Amend,
    ) -> Result<Result<AgentRecord, NotAmended>, Unavailable> {
        self.amended(key, change, false).await
    }

    /// Changes something about a member of the fleet, an agent of the roster or a janitor:
    /// what the janitors' own routes change. What a chat's controls change goes through
    /// [`Self::amend`], which finds no janitor.
    pub async fn amend_any(
        &self,
        key: String,
        change: Amend,
    ) -> Result<Result<AgentRecord, NotAmended>, Unavailable> {
        self.amended(key, change, true).await
    }

    async fn amended(
        &self,
        key: String,
        change: Amend,
        of_any: bool,
    ) -> Result<Result<AgentRecord, NotAmended>, Unavailable> {
        let amended = self
            .ask(|answer| Ask::Amend {
                key,
                change,
                of_any,
                answer,
            })
            .await?;
        Ok(match amended {
            Ok(Amended { record, taken }) => {
                // An agent whose thread has ended takes nothing, and says nothing either.
                let _ = taken.await;
                Ok(record)
            }
            Err(why) => Err(why),
        })
    }

    /// Marks a helper done, failed or working again. `by` is the agent that marks it, which
    /// has to be the one that made it; nobody named is the user. Answers the state it then
    /// has, or the Python Host's refusal.
    pub async fn mark(
        &self,
        key: String,
        state: String,
        by: String,
    ) -> Result<Result<String, Told>, Unavailable> {
        self.ask(|answer| Ask::Mark {
            key,
            state,
            by,
            answer,
        })
        .await
    }

    /// Moves a helper that was explicitly stopped via `/stop` out of `running` into
    /// `ended-unreported` when it has no active turn, unpaused queue, background job,
    /// or running child helper left.
    pub async fn helper_stopped(&self, agent_id: String) -> Result<Option<String>, Unavailable> {
        self.ask(|answer| Ask::HelperStopped { agent_id, answer })
            .await
    }

    /// Says that one agent wrote to another, both by their ids: when the two are a helper
    /// and the agent that made it, the helper moves. Answers when it has.
    pub async fn noted(&self, sender: String, target: String) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Noted {
            sender,
            target,
            answer,
        })
        .await
    }

    /// Adds an agent that comes from another Host, under the identity it had there. The inner
    /// error says why it cannot be taken.
    pub(crate) async fn adopt(
        &self,
        record: AgentRecord,
    ) -> Result<Result<Adopted, String>, Unavailable> {
        self.ask(|answer| Ask::Adopt { record, answer }).await
    }

    pub async fn stored_agent(&self, id: String) -> Result<Option<AgentRecord>, Unavailable> {
        self.ask(|answer| Ask::StoredAgent { id, answer }).await
    }
    pub async fn past_ledger(
        &self,
        plan: String,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        self.ask(|answer| Ask::PastLedger {
            plan,
            after,
            limit,
            answer,
        })
        .await
    }

    /// Removes an agent from the fleet. Its history stays on disk. Returns whether it was there.
    pub async fn remove(&self, session: String) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::Remove { session, answer }).await
    }

    /// Makes an agent the one that is open. `None` when there is no such agent.
    pub async fn select(&self, session: String) -> Result<Option<AgentRecord>, Unavailable> {
        self.ask(|answer| Ask::Select {
            session,
            announce: true,
            answer,
        })
        .await
    }

    /// Makes an agent the one that is open because it was written to. Nobody is told.
    pub async fn open(&self, session: String) -> Result<Option<AgentRecord>, Unavailable> {
        self.ask(|answer| Ask::Select {
            session,
            announce: false,
            answer,
        })
        .await
    }

    /// Issues a pairing code. The inner error says why the request cannot be met.
    pub async fn issue(
        &self,
        device_name: String,
        scope: Scope,
        ttl_seconds: i64,
    ) -> Result<Result<Issued, String>, Unavailable> {
        self.ask(|answer| Ask::Issue {
            device_name,
            scope,
            ttl_seconds,
            answer,
        })
        .await
    }

    /// Hands a pairing code in. The inner error says why it was not taken.
    pub async fn exchange(
        &self,
        code: String,
        device_name: String,
    ) -> Result<Result<Paired, String>, Unavailable> {
        self.ask(|answer| Ask::Exchange {
            code,
            device_name,
            answer,
        })
        .await
    }

    /// Takes a device's right to speak away. Returns whether it had one.
    pub async fn revoke(&self, device_id: String) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::Revoke { device_id, answer }).await
    }

    /// The public device records, including those removed from the active directory.
    pub(crate) async fn paired_device_history(&self) -> Result<Vec<Device>, Unavailable> {
        self.ask(|answer| Ask::PairedDeviceHistory { answer }).await
    }

    /// Registers a push token. The inner error is why it was refused.
    pub async fn push_register(
        &self,
        registration: PushRegistration,
    ) -> Result<Result<(), devices::Refused>, Unavailable> {
        self.ask(|answer| Ask::PushRegister {
            registration,
            answer,
        })
        .await
    }

    /// Stops pushes to live rows. Answers how many rows it stopped.
    pub async fn push_disable(
        &self,
        token: String,
        owner: String,
        only_owner: Option<String>,
    ) -> Result<Result<usize, devices::Refused>, Unavailable> {
        self.ask(|answer| Ask::PushDisable {
            token,
            owner,
            only_owner,
            answer,
        })
        .await
    }

    /// Makes a persona, or changes the one named `original`. The inner error is why not,
    /// in the Python Host's words. Answers the persona as an app is told it.
    pub async fn persona_write(
        &self,
        original: Option<String>,
        said: PersonaSaid,
        fetched: VoiceCatalogue,
    ) -> Result<Result<serde_json::Value, String>, Unavailable> {
        self.ask(|answer| Ask::PersonaWrite {
            original,
            said,
            fetched,
            announce: true,
            answer,
        })
        .await
    }

    /// Makes a persona minted as an agent's contact (`contact_minting.mint_contact`): as
    /// [`Self::persona_write`] makes one, without telling the apps the personas changed.
    pub async fn persona_mint(
        &self,
        said: PersonaSaid,
        fetched: VoiceCatalogue,
    ) -> Result<Result<serde_json::Value, String>, Unavailable> {
        self.ask(|answer| Ask::PersonaWrite {
            original: None,
            said,
            fetched,
            announce: false,
            answer,
        })
        .await
    }

    /// Keeps a picture made for a contact ([`Ask::PictureMade`]). Its name where it was kept;
    /// `None`: the contact is gone, built in, or has a picture or symbol of its own by now.
    pub async fn picture_made(
        &self,
        persona_id: String,
        picture: Vec<u8>,
    ) -> Result<Option<String>, Unavailable> {
        self.ask(|answer| Ask::PictureMade {
            persona_id,
            picture,
            answer,
        })
        .await
    }

    pub(crate) async fn portrait_status(
        &self,
        id: String,
    ) -> Result<(Option<ComputerJob>, u32), Unavailable> {
        self.ask(|answer| Ask::PortraitStatus { id, answer }).await
    }
    pub(crate) async fn begin_portraits(
        &self,
        agent: String,
    ) -> Result<portrait_jobs::Admission, Unavailable> {
        self.ask(|answer| Ask::BeginPortraits { agent, answer })
            .await
    }
    pub(crate) async fn accept_portraits(
        &self,
        id: String,
        generation: u64,
        publication: portrait_jobs::Publication,
        bytes: [Vec<u8>; 2],
    ) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::AcceptPortraits {
            id,
            generation,
            publication: Box::new(publication),
            bytes,
            answer,
        })
        .await
    }

    /// Removes a persona the owner made. Answers whether there was one of that name.
    pub(crate) async fn persona_remove(&self, name: String) -> Result<PersonaRemoval, Unavailable> {
        self.ask(|answer| Ask::PersonaRemove { name, answer }).await
    }

    /// Sets settings, each a text under its key. They are there for every reader when this
    /// returns, and after a restart.
    pub async fn set(&self, settings: Vec<(String, String)>) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Set { settings, answer }).await?
    }

    pub(crate) async fn migrate_voices(
        &self,
        view: clarp_kernel::voice_profile::HostView,
        mode: VoiceMigration,
    ) -> Result<Result<serde_json::Value, String>, Unavailable> {
        self.ask(|answer| Ask::VoiceMigration {
            view: Box::new(view),
            mode,
            answer,
        })
        .await?
    }

    pub(crate) async fn set_coordination(
        &self,
        chat: Option<(String, String)>,
        choice: Option<clarp_kernel::hidden_coordination::Visibility>,
    ) -> Result<clarp_kernel::hidden_coordination::Visibility, Unavailable> {
        self.ask(|answer| Ask::SetCoordination {
            chat,
            choice,
            answer,
        })
        .await
    }

    pub(crate) async fn set_chat_view(
        &self,
        agent: String,
        session: String,
        view: clarp_kernel::chat_view::View,
    ) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::SetChatView {
            agent,
            session,
            view,
            answer,
        })
        .await
    }

    /// Leaves something small with the Host under a key, in the table of its kind (where a
    /// phone said it is), or takes it away (`None`). It is there after a restart. A kind's
    /// table is its own: nothing the fleet keeps for itself can be written this way.
    pub async fn keep(
        &self,
        kind: &'static str,
        key: String,
        value: Option<Vec<u8>>,
    ) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Keep {
            kind,
            key,
            value,
            answer,
        })
        .await?
    }

    /// A write nothing waits on failed: said once in the Host's own log, by the kind of
    /// record and the store's words, never by what was to be written.
    pub fn unkept(&self, kind: &str, why: &str) {
        self.log.unkept(kind, why);
    }

    pub fn unread(&self, kind: &str, why: &str) {
        self.log.unread(kind, why);
    }

    /// Keeps as [`Self::keep`] does, for a caller that waits on nothing: a failure is said.
    pub async fn keep_said(&self, kind: &'static str, key: String, value: Option<Vec<u8>>) {
        if let Err(why) = self.keep(kind, key, value).await {
            self.unkept(kind, &why.0);
        }
    }

    pub async fn keep_together(
        &self,
        rows: Vec<(&'static str, String, Vec<u8>)>,
    ) -> Result<(), Unavailable> {
        self.change_together(rows, Vec::new()).await
    }

    pub async fn change_together(
        &self,
        rows: Vec<(&'static str, String, Vec<u8>)>,
        deletes: Vec<(&'static str, String)>,
    ) -> Result<(), Unavailable> {
        if rows.is_empty() && deletes.is_empty() {
            return Ok(());
        }
        let writes = rows
            .into_iter()
            .map(|(kind, key, value)| (shelf(kind), key, Some(value)))
            .chain(
                deletes
                    .into_iter()
                    .map(|(kind, key)| (shelf(kind), key, None)),
            )
            .collect();
        self.ask(|answer| Ask::KeepTogether { writes, answer })
            .await?
    }

    pub async fn opening_audio(
        &self,
        agent: &str,
        turn: u64,
    ) -> Result<Option<Vec<u8>>, Unavailable> {
        self.ask(|answer| Ask::OpeningAudio {
            agent: agent.to_owned(),
            turn,
            answer,
        })
        .await?
    }

    /// What was left of a kind under a key.
    pub async fn kept(
        &self,
        kind: &'static str,
        key: String,
    ) -> Result<Option<Vec<u8>>, Unavailable> {
        let key = Some(key);
        let found = self.ask(|answer| Ask::Kept { kind, key, answer }).await??;
        Ok(found.into_iter().next().map(|(_, value)| value))
    }

    /// Everything that was left of a kind, ordered by key.
    pub async fn kept_all(&self, kind: &'static str) -> Result<Left, Unavailable> {
        let kept: Left = self
            .ask(|answer| Ask::Kept {
                kind,
                key: None,
                answer,
            })
            .await??;
        // A copy set aside and a row left out are no desk's: the fleet's own read hides them
        // (`Fleet::kept`).
        Ok(kept)
    }

    /// Every record of a kind of rows, judged as its desk's type as it is read (`kept.rs`): those
    /// that can be read, and one that cannot left out, counted and said.
    pub async fn kept_rows<T: serde::de::DeserializeOwned>(
        &self,
        kind: &'static str,
    ) -> Result<crate::kept::Rows<T>, Unavailable> {
        let as_type = Some(crate::kept::fits::<T> as fn(&[u8]) -> bool);
        let listed = self
            .ask(|answer| Ask::Listed {
                kind,
                as_type,
                answer,
            })
            .await??;
        Ok(crate::kept::typed(listed))
    }

    /// Every record of a kind judged when read, each judged as it is read by the one judge
    /// (`kept.rs`): those that are its desk's, ordered by key. The only way such a kind is
    /// read whole.
    pub async fn kept_listed(&self, kind: &'static str) -> Result<Left, Unavailable> {
        let listed = self
            .ask(|answer| Ask::Listed {
                kind,
                as_type: None,
                answer,
            })
            .await??;
        Ok(listed.read)
    }

    /// One record of a kind, read when its desk asks for it (`kept.rs`): one that is not its
    /// desk's is judged (a book's set aside under `<key>.unreadable` first, a write the store
    /// refuses being the answer), counted and said, and the desk is answered nothing.
    pub async fn kept_book(
        &self,
        kind: &'static str,
        key: String,
    ) -> Result<Option<Vec<u8>>, Unavailable> {
        Ok(self.judged(kind, key).await?.read())
    }

    /// What `kept_book` reads, with whether a record was there and did not fit, for a desk that
    /// would otherwise write over what it could not see.
    pub async fn judged(
        &self,
        kind: &'static str,
        key: String,
    ) -> Result<crate::kept::Found, Unavailable> {
        self.ask(|answer| Ask::Judged { kind, key, answer }).await?
    }

    /// A book's document, read entry by entry through the loader: a document that is not its
    /// desk's is set aside (`kept_book`); an entry that is not is carried out of it, counted and
    /// said, to be put back with every save (`kept::saved`).
    pub async fn read_book<B, I>(
        &self,
        kind: &'static str,
        key: &str,
        fields: &[&str],
    ) -> Result<(B, crate::kept::Carried), Unavailable>
    where
        B: serde::de::DeserializeOwned + Default,
        I: serde::de::DeserializeOwned,
    {
        let kept = self.kept_book(kind, key.to_string()).await?;
        let Some(mut document) =
            kept.and_then(|kept| serde_json::from_slice::<serde_json::Value>(&kept).ok())
        else {
            return Ok((B::default(), crate::kept::Carried::default()));
        };
        let carried = crate::kept::carry::<B, I>(&mut document, fields);
        for at in carried.labels() {
            self.leave_out(kind, &format!("{key}#{at}"));
        }
        let book = serde_json::from_value(document).unwrap_or_default();
        Ok((book, carried))
    }

    /// After a book's save: an entry carried out of it whose key the desk wrote since is repaired
    /// by that write (`Carried::written_over`): said as written anew, counted and carried no more.
    pub fn written_over(
        &self,
        kind: &str,
        key: &str,
        carried: &std::sync::Mutex<crate::kept::Carried>,
        saved: &impl serde::Serialize,
    ) {
        let Ok(document) = serde_json::to_value(saved) else {
            return;
        };
        let Ok(mut carried) = carried.lock() else {
            return;
        };
        for (field, entry) in carried.written_over(&document) {
            carried.forget(&field, &entry);
            let at = format!("{key}#{field}.{entry}");
            self.left_out.written(&shelf(kind), &at, &self.log);
        }
    }

    /// A record of a kind left out by a desk that could not use it: counted and said by its
    /// kind and key, as the loader leaves one out.
    pub fn leave_out(&self, kind: &str, key: &str) {
        self.left_out.left_out(&shelf(kind), key, &self.log);
    }

    /// A record left out by a desk is now used after all: no longer counted, and said.
    pub fn recovered(&self, kind: &str, key: &str) {
        self.left_out.recovered(&shelf(kind), key, &self.log);
    }

    /// Says what became of a push to a token. Does not wait.
    pub fn pushed(&self, token: String, outcome: Pushed) {
        let _ = self.tx.send(Ask::Pushed { token, outcome });
    }

    pub async fn computer_jobs(&self) -> Result<Vec<Job>, Unavailable> {
        self.ask(|answer| Ask::ComputerJobs { answer }).await
    }
    pub async fn computer_job(&self, id: String) -> Result<Option<ComputerJob>, Unavailable> {
        self.ask(|answer| Ask::ComputerJob { id, answer }).await
    }
    /// Completes once this generation is no longer active. An absent, terminal or
    /// superseded run returns immediately. A closed fleet reports an error.
    pub async fn wait_computer_job_end(
        &self,
        id: String,
        generation: u64,
    ) -> Result<(), Unavailable> {
        if let Some(mut signal) = self
            .ask(|answer| Ask::WatchComputerJob {
                id,
                generation,
                answer,
            })
            .await?
        {
            signal
                .wait_for(|ended| *ended)
                .await
                .map_err(|_| Unavailable::new("the fleet is closed".into()))?;
        }
        Ok(())
    }

    /// An internal caller registers its kind, then uses the same generation-fenced
    /// commands as an agent worker. There is no public route to manufacture jobs.
    pub async fn change_computer_job(
        &self,
        command: JobCommand,
    ) -> Result<Result<JobChange, ComputerJobRefusal>, Unavailable> {
        self.ask(|answer| Ask::ChangeComputerJob {
            command,
            writes: Vec::new(),
            answer,
        })
        .await
    }

    /// Commit a successful generation together with its results. A cancelled, ended or
    /// superseded generation cannot publish any of these records.
    pub(crate) async fn finish_computer_job_with(
        &self,
        id: String,
        generation: u64,
        rows: Vec<(&'static str, String, Option<Vec<u8>>)>,
    ) -> Result<Result<JobChange, ComputerJobRefusal>, Unavailable> {
        let command = JobCommand::Finish {
            id,
            generation,
            worker: clarp_kernel::jobs::Worker::none(),
            failed: None,
        };
        let writes = rows
            .into_iter()
            .map(|(kind, key, value)| (shelf(kind), key, value))
            .collect();
        self.ask(|answer| Ask::ChangeComputerJob {
            command,
            writes,
            answer,
        })
        .await
    }

    /// Gives a background job's id to an agent. A job's id is one name on the whole Host:
    /// the inner error identifies its existing owner.
    pub async fn claim_job(
        &self,
        job_id: String,
        agent_id: String,
    ) -> Result<Result<(), JobOwner>, Unavailable> {
        self.ask(|answer| Ask::ClaimJob {
            job_id,
            agent_id,
            answer,
        })
        .await
    }

    /// The agent a background job's id belongs to.
    pub async fn job_owner(&self, job_id: String) -> Result<Option<String>, Unavailable> {
        self.ask(|answer| Ask::JobOwner { job_id, answer }).await
    }
}

struct Fleet {
    versions: Arc<crate::cli_version::Cache>,
    launch_usage: Arc<Ledger>,
    cwd_owners: Arc<Owners>,
    delegation_desk: delegations::Desk,
    works: Works,
    store: Box<dyn KeyValue>,
    members: Vec<Arc<Member>>,
    /// The agents that were removed, by id: their name and session as last kept.
    gone: BTreeMap<String, (String, String)>,
    /// The agents being removed whose thread has not answered its close yet, by id: when they
    /// were deleted. Their tombstone is kept; nothing else of their removal is done yet.
    closing: BTreeMap<String, i64>,
    focus: Option<String>,
    /// The devices that may speak, by the digest of their token.
    devices: HashMap<String, Arc<Device>>,
    /// Which agent each background job's id belongs to. The job itself is in that agent's
    /// log; this is only the way to it.
    jobs: HashMap<String, String>,
    computer_jobs: computer_jobs::ComputerJobs,
    /// The register of push devices.
    push: PushBook,
    /// Older Rust Hosts kept peers in the fleet table, before peers.json.
    legacy_peers: Arc<BTreeMap<String, Peer>>,
    /// The owner's settings, by key.
    settings: BTreeMap<String, String>,
    /// The personas the owner made, and how he made built-in ones look.
    book: Arc<Book>,
    directory: watch::Sender<Arc<Directory>>,
    epochs: Arc<FleetEpochs>,
    /// The names of the agents the Host keeps and does not run: those it could not read
    /// (where their bytes name them) and those it could not set up. Nobody else gets them.
    held: Vec<crate::kept::Name>,
}

pub(crate) fn non_empty(text: &str) -> Option<String> {
    Some(text.trim().to_string()).filter(|text| !text.is_empty())
}

/// The backend an agent runs on. One bound to a provider of its own runs on a bound backend
/// of its own, and never on the machine's: where its binding cannot be used (it names half of one,
/// or mismatches its backend) it is not run at all.
pub(crate) fn backend_of(record: &AgentRecord) -> Result<Arc<dyn clarp_backend::Backend>, String> {
    match record.binding() {
        Ok(Some(AgentBinding::Codex(own))) => return Ok(clarp_backend::codex_bound(own)),
        Ok(Some(AgentBinding::Agy(own))) => return Ok(clarp_backend::agy_acp_bound(own)),
        Ok(None) => {}
        Err(why) => return Err(format!("agent {}: {why}", record.session)),
    }
    if record.backend == clarp_backend::LEGACY_AGY {
        return Ok(clarp_backend::legacy_agy());
    }
    clarp_backend::by_id(&record.backend)
        .ok_or_else(|| format!("this Host has no backend named `{}`", record.backend))
}

/// Whether a turn of an agent with this binding may start: none, or a usable one whose
/// provider configuration validates cleanly. `Err`: the words of a provider mismatch the turn
/// ends with, started nowhere.
pub(crate) fn admitted(binding: &Result<Option<AgentBinding>, String>) -> Result<(), String> {
    match binding {
        Ok(None) => Ok(()),
        Ok(Some(own)) => own.admits(),
        Err(why) => Err(why.clone()),
    }
}

/// Whether an agent of this tool may be bound to the given Codex or Antigravity home and
/// provider: matching backend, both halves well formed, not both set at once, and a home that is
/// a directory. `Err`: `(code, why)` in words for whoever asked. The config file (`config.toml`
/// or `provider.toml`) is validated fail-closed when a turn starts, not here: it may be put right
/// after the agent is made.
pub(crate) fn check_binding(
    backend: &str,
    codex_home: &str,
    codex_provider: &str,
    agy_home: &str,
    agy_provider: &str,
) -> Result<(), (&'static str, String)> {
    let has_codex = !codex_home.is_empty() || !codex_provider.is_empty();
    let has_agy = !agy_home.is_empty() || !agy_provider.is_empty();
    if has_codex && has_agy {
        return Err((
            "invalid_provider",
            "codex and agy provider bindings cannot be set together".into(),
        ));
    }
    if has_codex {
        if backend != "codex" {
            return Err((
                "invalid_codex_provider",
                "codex_home and codex_provider are for Codex agents only".into(),
            ));
        }
        let own = clarp_backend::own_provider::OwnProvider::new(codex_home, codex_provider)
            .map_err(|why| ("invalid_codex_provider", why))?;
        if !own.home.is_dir() {
            return Err((
                "invalid_codex_provider",
                "codex_home is not a directory".into(),
            ));
        }
        return Ok(());
    }
    if has_agy {
        if backend != clarp_backend::agy_acp::ID {
            return Err((
                "invalid_agy_provider",
                "agy_home and agy_provider are for agy-acp agents only".into(),
            ));
        }
        let own = clarp_backend::own_provider::AgyOwnProvider::new(agy_home, agy_provider)
            .map_err(|why| ("invalid_agy_provider", why))?;
        if !own.home.is_dir() {
            return Err(("invalid_agy_provider", "agy_home is not a directory".into()));
        }
    }
    Ok(())
}

/// The binding to a provider of its own, and the choice of cloud speech, an agent is made or
/// started again with: what the request says, else what it had.
fn bound_as(
    request: &CreateAgentRequest,
    backend: &str,
    before: Option<&AgentRecord>,
) -> Result<(String, String, String, String, Option<bool>), NotMade> {
    let kept = |said: &Option<String>, had: Option<&String>| match said {
        Some(said) => said.trim().to_string(),
        None => had.cloned().unwrap_or_default(),
    };
    let codex_home = kept(&request.codex_home, before.map(|had| &had.codex_home));
    let codex_provider = kept(
        &request.codex_provider,
        before.map(|had| &had.codex_provider),
    );
    let agy_home = kept(&request.agy_home, before.map(|had| &had.agy_home));
    let agy_provider = kept(&request.agy_provider, before.map(|had| &had.agy_provider));
    let cloud_speech = request
        .cloud_speech
        .or_else(|| before.and_then(|had| had.cloud_speech));
    if !codex_home.is_empty()
        || !codex_provider.is_empty()
        || !agy_home.is_empty()
        || !agy_provider.is_empty()
    {
        check_binding(
            backend,
            &codex_home,
            &codex_provider,
            &agy_home,
            &agy_provider,
        )
        .map_err(|(code, why)| Told::new(400, code, why))?;
    }
    Ok((
        codex_home,
        codex_provider,
        agy_home,
        agy_provider,
        cloud_speech,
    ))
}

/// Shared per-Host resources built once during fleet startup and reused across all agent setups.
struct SharedSetup {
    teams: Option<Arc<crate::features::teams::runtime::TurnTeams>>,
    network: Arc<dyn crate::network::Check>,
    cold_starts: Arc<crate::cold_starts::ColdStarts>,
    delegation_dir: String,
    epoch: String,
}

impl SharedSetup {
    fn from_works(works: &Works) -> Self {
        Self {
            teams: works.teams.as_ref().map(|desk| {
                Arc::new(crate::features::teams::runtime::TurnTeams {
                    desk: desk.clone(),
                    hub: works.hub.clone(),
                })
            }),
            network: crate::network::checker(works.config.network_down_file.clone()),
            cold_starts: crate::cold_starts::shared(),
            delegation_dir: works
                .config
                .data_dir
                .join("delegations")
                .to_string_lossy()
                .into_owned(),
            epoch: works.hub.epoch().to_string(),
        }
    }
}

fn setup(
    works: &Works,
    desk: &delegations::Desk,
    versions: &Arc<crate::cli_version::Cache>,
    record: &AgentRecord,
) -> Result<Setup, String> {
    let shared = SharedSetup::from_works(works);
    setup_with_shared(works, desk, versions, &shared, record)
}

fn setup_with_shared(
    works: &Works,
    desk: &delegations::Desk,
    versions: &Arc<crate::cli_version::Cache>,
    shared: &SharedSetup,
    record: &AgentRecord,
) -> Result<Setup, String> {
    let backend = backend_of(record)?;
    let dir = works.config.data_dir.join("agents").join(&record.agent_id);
    // An OpenCode or DeepSeek agent's turns, its kept server and its terminal use an OpenCode
    // database of the agent's own, never one shared by every agent's server.
    let opencode_store = (crate::lane::Tool::of(&record.backend)
        == Some(crate::lane::Tool::OpenCode))
    .then(|| clarp_backend::opencode_store::env(&dir))
    .into_iter()
    .flatten();
    let profile = Profile {
        agent_id: record.agent_id.clone(),
        session: record.session.clone(),
        conversation_id: record.conversation_id.clone(),
        dir,
        run_dir: works.config.run_dir.clone(),
        cwd: PathBuf::from(&record.cwd),
        model: non_empty(&record.model),
        effort: non_empty(&record.effort),
        // Populated lazily on `Worker::open()` so booting with 1,000+ dormant agents avoids
        // re-parsing owner voice tables and pinning `Told` strings for agents that never wake.
        told: None,
        tool_env: works
            .tool_env
            .iter()
            .cloned()
            .chain(std::iter::once((
                "CLARP_DELEGATION_DIR".into(),
                shared.delegation_dir.clone(),
            )))
            .chain(std::iter::once((
                "CLARP_SESSION".into(),
                record.session.clone(),
            )))
            .chain(opencode_store)
            .collect(),
        stop_grace_ms: STOP_GRACE_MS,
        keep_spools: works.config.keep_spools,
        accounts: works.config.accounts,
        epoch: shared.epoch.clone(),
        hides_coordination: clarp_kernel::coordination::can_leave_note(
            &record.agent_id,
            Some(&record.backend),
            works.turns.has_key(),
        ),
    };
    Ok(Setup {
        teams: shared.teams.clone(),
        versions: versions.clone(),
        delegation_rejoin: desk.for_worker(),
        runtime: works.runtime.clone(),
        opening_gate: works.opening_gate.clone(),
        record: record.clone(),
        mcp_strict: works.config.mcp_strict,
        profile,
        backend,
        engine: works.engine.clone(),
        codecs: works.codecs.clone(),
        launcher: works.launcher.clone(),
        clock: works.clock.clone(),
        hub: works.hub.clone(),
        revisions: works.revisions.clone(),
        jobs_checked_every: std::time::Duration::from_millis(works.config.jobs_checked_every_ms),
        stalled_turn_ms: works.config.stalled_turn_ms,
        pusher: works.pusher.clone(),
        blobs: works.blobs.clone(),
        speaks: works.speaks.clone(),
        telling: works.telling.clone(),
        tally: works.tally.clone(),
        turns: works.turns.clone(),
        pools: works.pools.clone(),
        network: shared.network.clone(),
        cold_starts: shared.cold_starts.clone(),
    })
}

fn retire_goals(works: &Works, record: &AgentRecord, at: i64) -> Result<(), String> {
    let mut log = works
        .engine
        .open(
            &works.config.data_dir.join("agents").join(&record.agent_id),
            works.codecs.clone(),
        )
        .map_err(|e| e.to_string())?;
    clarp_actor::retire_goal_ledger(log.as_mut(), at).map_err(|e| e.to_string())
}

/// What is counted of a deleted agent whose goals could not be retired yet: it is tried again at
/// the next start.
const RETIRE: &str = "agent-ledger";

/// Opens the fleet from its store, starts a thread for every agent in it, and returns the way
/// to the fleet's own thread.
pub fn start(works: Works, store: Box<dyn KeyValue>) -> Result<FleetHandle, String> {
    let (fleet, agents) = read(works, store)?;
    agents.begin();
    Ok(fleet)
}

/// The agents of a fleet that is read, whose threads are not started yet (issue 935).
#[must_use = "an agent whose thread is not begun is never opened"]
pub struct Unopened(Vec<agent::Unopened>);

impl Unopened {
    /// Opens every active agent in two phases:
    /// 1. Fast-park every idle agent with a valid `boot-view.json` on a single background thread
    ///    (`boot-open-0`, ~0.1 ms/agent, zero SQLite opens, single contiguous allocator arena).
    /// 2. Open only the remaining cache-miss agents (live turns, active timers, modified logs, or
    ///    first cold boot) on a tight bounded pool (`2..=4` threads, halving glibc thread arena
    ///    fragmentation and Btrfs lock contention).
    pub fn begin(self) {
        if self.0.is_empty() {
            return;
        }
        for unopened in &self.0 {
            unopened.clear_glance();
        }
        let initial = Arc::new(std::sync::Mutex::new(self.0));
        let initial_for_thread = initial.clone();
        let spawned = std::thread::Builder::new()
            .name("boot-open-0".to_string())
            .spawn(move || {
                let all = std::mem::take(
                    &mut *initial_for_thread
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                Self::open_all(all);
            });
        if let Err(error) = spawned {
            eprintln!("clarp-host: a boot opener thread could not be started: {error}");
            let all = std::mem::take(
                &mut *initial
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            Self::open_all(all);
        }
    }

    fn open_all(all: Vec<agent::Unopened>) {
        let mut misses = Vec::new();
        for unopened in all {
            if let Some(miss) = unopened.try_fast_boot_cached() {
                misses.push(miss);
            }
        }
        if misses.is_empty() {
            return;
        }
        misses.sort_by_cached_key(agent::Unopened::boot_sort_key);
        let total_workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(2)
            .clamp(2, 4)
            .min(misses.len());
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            misses,
        )));
        let warm_budget = Arc::new(std::sync::atomic::AtomicUsize::new(
            agent::WARM_ACTIVE_AT_BOOT,
        ));
        for idx in 1..total_workers {
            let queue = queue.clone();
            let warm_budget = warm_budget.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("boot-open-{idx}"))
                .spawn(move || {
                    while let Some(unopened) = queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pop_front()
                    {
                        unopened.open_for_boot_uncached(&warm_budget);
                    }
                });
            if let Err(error) = spawned {
                eprintln!("clarp-host: a boot opener thread could not be started: {error}");
            }
        }
        while let Some(unopened) = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
        {
            unopened.open_for_boot_uncached(&warm_budget);
        }
    }
}

/// Opens the fleet from its store and returns the way to the fleet's own thread, with every
/// agent's handle in place and its thread still to begin ([`Unopened::begin`]). Everything the
/// fleet reads of its store at a start is read here, before any agent opens (issue 935): opened
/// all at once, the agents' logs keep the disk busy, and a read behind them waits as long.
pub fn read(works: Works, mut store: Box<dyn KeyValue>) -> Result<(FleetHandle, Unopened), String> {
    let (left, log) = (works.left_out.clone(), works.log.clone());
    let launch_table = shelf(LAUNCH_USAGE);
    // Every kind the Host keeps, read once before anything is opened: tables that `fleet::read`
    // immediately judges and parses below are skipped in the pre-walk so startup never scans or
    // deserializes `agent`, `job`, `launch-path-usage`, etc. twice (`kept.rs`).
    crate::kept::walk_except(
        store.as_mut(),
        &left,
        &log,
        &[
            SETTINGS,
            &launch_table,
            AGENTS,
            DEVICES,
            JOBS,
            PUSH,
            PERSONAS,
            LOOKS,
            PEERS,
        ],
    )
    .map_err(|e| e.to_string())?;
    // One pass for each kind: each record read as its desk's type, alone (`kept.rs`).
    macro_rules! read {
        ($type:ty, $table:expr) => {
            crate::kept::rows::<$type>(store.as_mut(), $table, &left, &log)
                .map_err(|e| e.to_string())?
        };
    }
    // The owner's settings have a dot in their key (`transcription.language`); what the
    // Host keeps for itself in the same table (its id, the focus) has none. They are read
    // first: what an agent's tool is told is worked out from them.
    let mut settings = BTreeMap::new();
    let mut computer_id = String::new();
    for (key, stored) in crate::kept::listed(store.as_mut(), SETTINGS, &left, &log)
        .map_err(|error| error.to_string())?
        .read
    {
        if key == "server_id" {
            computer_id = String::from_utf8(stored).map_err(|_| "invalid server id".to_owned())?;
        } else if key.contains('.') {
            settings.insert(key, String::from_utf8_lossy(&stored).into_owned());
        }
    }
    works.telling.settings_are(Arc::new(settings.clone()));
    let mut launch_usage = Ledger::new();
    for (key, usage) in read!(launches::Usage, &launch_table).read {
        launch_usage.insert(key, usage);
    }
    let launch_usage = Arc::new(launch_usage);
    let mut owners = Owners::new();
    let (tx, rx) = mpsc::channel();
    let tx = Arc::new(tx);
    let delegation_desk = delegations::Desk::open(&works, store.as_mut(), &tx)?;
    let versions = Arc::new(crate::cli_version::Cache::default());
    let shared_setup = SharedSetup::from_works(&works);
    let mut members = Vec::new();
    let mut unopened = Vec::new();
    let mut gone = BTreeMap::new();
    let agents = read!(AgentRecord, AGENTS);
    let mut held: Vec<crate::kept::Name> = agents.names;
    let deleted: HashSet<String> = agents
        .read
        .iter()
        .filter(|(_, record)| record.deleted_at_ms.is_some())
        .map(|(agent_id, _)| agent_id.clone())
        .collect();
    for (agent_id, mut record) in agents.read {
        if !record.is_oracle_internal {
            owners.insert(agent_id.clone(), (record.cwd.clone(), record.is_janitor));
        }
        delegation_desk.known_record(&record);
        if let Some(at) = record.deleted_at_ms {
            gone.insert(
                record.agent_id.clone(),
                (record.persona.clone(), record.session.clone()),
            );
            if !record.ledger_retired {
                // A ledger that cannot be retired now is retired at the next start: counted
                // until then, and the agent stays deleted.
                if retire_goals(&works, &record, at).is_err() {
                    left.retire_later(RETIRE, &agent_id, &log);
                    continue;
                }
                record.ledger_retired = true;
                let value = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
                store
                    .put(AGENTS, &agent_id, &value)
                    .map_err(|e| e.to_string())?;
            }
            continue;
        }
        // A helper whose parent was deleted, and whose removal did not come to it (its parent's
        // thread did not close in time, or the Host stopped first), loses it now, as removal
        // does.
        let parent_gone = record
            .parent_agent_id
            .as_ref()
            .is_some_and(|parent| deleted.contains(parent));
        let current = record.helper_state.as_deref().unwrap_or("");
        if let Some(moved) = helpers::next_state(current, "parent_gone").filter(|_| parent_gone) {
            record.helper_state = Some(moved.state.to_string());
            record.helper_completed_at_ms = moved.completed.then(|| works.clock.now_ms());
            let value = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
            store
                .put(AGENTS, &agent_id, &value)
                .map_err(|e| e.to_string())?;
        }
        match setup_with_shared(&works, &delegation_desk, &versions, &shared_setup, &record) {
            Ok(setup) => {
                // Archived agents stay dormant with no OS thread or open log.db until read or
                // restored on demand.
                let agent = if record.archived_at_ms.is_some() {
                    agent::dormant(setup)
                } else {
                    let (agent, thread) = agent::prepare(setup);
                    unopened.push(thread);
                    agent
                };
                members.push(Arc::new(Member { record, agent }));
            }
            // The agent stays in the store, and its names its own; a Host that has its
            // backend will run it.
            Err(why) => {
                eprintln!("clarp-host: agent {} is left out: {why}", record.session);
                left.not_run(&record.backend);
                held.push(crate::kept::Name {
                    agent_id: record.agent_id.clone(),
                    session: record.session.clone(),
                    persona: record.persona.clone(),
                    voice_id: record.voice_id.clone(),
                });
            }
        }
    }
    let focus = store
        .get(SETTINGS, FOCUS)
        .map_err(|error| error.to_string())?
        .and_then(|stored| String::from_utf8(stored).ok())
        .filter(|agent_id| {
            members.iter().any(|member| {
                member.record.agent_id == *agent_id && !member.record.is_oracle_internal
            })
        });
    let mut devices = HashMap::new();
    for (_, device) in read!(Device, DEVICES).read {
        if device.revoked_at.is_none() {
            devices.insert(device.token_hash.clone(), Arc::new(device));
        }
    }
    let computer_jobs = computer_jobs::ComputerJobs::open(
        store.as_ref(),
        computer_id,
        &works.revisions,
        &works.left_out,
    )?;
    let mut jobs = HashMap::new();
    for (job_id, stored) in crate::kept::listed(store.as_mut(), JOBS, &left, &log)
        .map_err(|error| error.to_string())?
        .read
    {
        jobs.insert(job_id, String::from_utf8_lossy(&stored).into_owned());
    }
    let mut push = PushBook::new();
    for (_, row) in read!(PushRow, PUSH).read {
        push.apply(&[row]);
    }
    // The personas the owner made, and the looks he gave built-in ones.
    let made: Vec<Made> = read!(Made, PERSONAS)
        .read
        .into_iter()
        .map(|(_, made)| made)
        .collect();
    let looks: Vec<Look> = read!(Look, LOOKS)
        .read
        .into_iter()
        .map(|(_, look)| look)
        .collect();
    let book = Arc::new(Book::new(made, looks));
    let mut peers = BTreeMap::new();
    for (name, peer) in read!(Peer, PEERS).read {
        peers.insert(name, peer);
    }
    let legacy_peers = Arc::new(peers);
    // Defer `store.maintain()` to the background `fleet` thread so startup never blocks
    // `/server-info` behind WAL checkpoints, incremental vacuum, or Btrfs fsync stalls.
    let (roster, janitors, oracle_internal) = apart(&members);
    let cwd_owners = Arc::new(owners);
    let (directory, read) = watch::channel(Arc::new(Directory {
        launch_usage: launch_usage.clone(),
        cwd_owners: cwd_owners.clone(),
        members: roster,
        janitors,
        oracle_internal,
        focus: focus.clone(),
        devices: devices.clone(),
        push: Arc::new(push.clone()),
        legacy_peers: legacy_peers.clone(),
        settings: Arc::new(settings.clone()),
        coordination: crate::hidden_coordination::Roster::of(
            &settings,
            members.iter().map(|member| &member.record),
        ),
        personas: book.clone(),
        gone: Arc::new(gone.clone()),
        index: OnceLock::new(),
    }));
    let read = Arc::new(read);
    if let Err(why) = works.hub.queue_roster(&read) {
        works.log.unkept("queue roster", why);
    }
    let log = works.log.clone();
    let delegation_view = delegation_desk.for_worker();
    let left_out = works.left_out.clone();
    // A write to a key that was left out is the owner's repair: it is said, and no longer
    // counted.
    let store: Box<dyn KeyValue> = Box::new(crate::kept::Watched::new(
        store,
        left_out.clone(),
        log.clone(),
    ));
    let epochs = Arc::new(FleetEpochs::default());
    let fleet = Fleet {
        versions,
        launch_usage,
        cwd_owners,
        delegation_desk,
        works,
        store,
        members,
        gone,
        closing: BTreeMap::new(),
        focus,
        devices,
        jobs,
        computer_jobs,
        push,
        legacy_peers,
        settings,
        book,
        directory,
        epochs: epochs.clone(),
        held,
    };
    std::thread::Builder::new()
        .name("fleet".to_string())
        .spawn(move || fleet.run(&rx))
        .map_err(|error| format!("the fleet's thread could not be started: {error}"))?;
    Ok((
        FleetHandle {
            delegation_view,
            peer_snapshot: Arc::default(),
            tx,
            directory: read,
            epochs,
            log,
            left_out,
        },
        Unopened(unopened),
    ))
}

fn read_opening_audio(
    store: &dyn KeyValue,
    agent: &str,
    turn: u64,
) -> Result<Option<Vec<u8>>, clarp_ports::kv::StoreError> {
    match clarp_kernel::rings::binding::key(agent, turn) {
        Some(key) => store.get(&shelf("opening_by_turn"), &key),
        None => Ok(None),
    }
}

impl Fleet {
    fn run(mut self, rx: &mpsc::Receiver<Ask>) {
        /// How the journal names this thread when one request holds it long.
        const THREAD: &str = "the fleet's thread";
        const MAINTENANCE_EVERY: Duration = Duration::from_secs(600);
        const INITIAL_MAINTENANCE_AFTER: Duration = Duration::from_secs(5);
        const BULK_DELETE_MAINTAIN_THRESHOLD: usize = 32;
        let every = Duration::from_millis(self.works.config.helpers_checked_every_ms.max(1));
        let started = Instant::now();
        let mut looked = started;
        let mut maintained = started;
        let mut initial_maintain_done = false;
        let mut pending_deletes: usize = 0;
        loop {
            // Now and then the fleet looks after the helpers nobody speaks of any more.
            let helper_wait = every.saturating_sub(looked.elapsed());
            let wait = if !initial_maintain_done {
                helper_wait.min(INITIAL_MAINTENANCE_AFTER.saturating_sub(started.elapsed()))
            } else {
                helper_wait
            };
            let ask = match rx.recv_timeout(wait) {
                Ok(ask) => Some(ask),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if looked.elapsed() >= every {
                looked = Instant::now();
                let _held = crate::held::Held::new(THREAD, "its look after the helpers");
                if let Err(why) = self.look_after_helpers() {
                    eprintln!(
                        "clarp-host: the helpers could not be looked after: {}",
                        why.0
                    );
                }
            }
            let initial_due =
                !initial_maintain_done && started.elapsed() >= INITIAL_MAINTENANCE_AFTER;
            let periodic_due = maintained.elapsed() >= MAINTENANCE_EVERY;
            if ask.is_none() && (initial_due || periodic_due) {
                initial_maintain_done = true;
                maintained = Instant::now();
                pending_deletes = 0;
                let _ = self.store.maintain();
            }
            let Some(ask) = ask else { continue };
            let _held = crate::held::Held::new(THREAD, ask.kind());
            // Each answer goes to whoever asked. One who has gone by then is told nothing:
            // nobody is left to tell, and what was done is done (and said, where it failed).
            match ask {
                Ask::DelegationMismatch(m) => {
                    let id = m.id().to_owned();
                    if let Err(why) = self.reconcile_mismatch(m) {
                        self.works.log.unkept("delegation", &format!("{id}: {why}"));
                    }
                }
                Ask::GoalDelegation { request, answer } => {
                    let _ = answer.send(Ok(self.delegation_request(request)));
                }
                Ask::Create {
                    request,
                    forked,
                    contact,
                    catalogue,
                    answer,
                } => {
                    let _ = answer.send(Ok(self.create(request, forked, contact, &catalogue)));
                }
                Ask::StartAgain {
                    replaces,
                    request,
                    dry,
                    answer,
                } => {
                    let _ = answer.send(Ok(self.start_again(&replaces, request, dry)));
                }
                Ask::Mark {
                    key,
                    state,
                    by,
                    answer,
                } => {
                    let _ = answer.send(self.mark(&key, &state, &by));
                }
                Ask::HelperStopped { agent_id, answer } => {
                    let _ = answer.send(self.helper_stopped(&agent_id));
                }
                Ask::Noted {
                    sender,
                    target,
                    answer,
                } => {
                    let _ = answer.send(self.noted(&sender, &target));
                }
                Ask::Amend {
                    key,
                    change,
                    of_any,
                    answer,
                } => {
                    let _ = answer.send(self.amend(&key, change, of_any));
                }
                Ask::MakeJanitor { seed, answer } => {
                    let _ = answer.send(Ok(self.make_janitor(seed)));
                }
                Ask::EnsureOracleInternal {
                    backend,
                    model,
                    effort,
                    answer,
                } => {
                    let _ = answer.send(self.ensure_oracle_internal(backend, model, effort));
                }
                Ask::Adopt { record, answer } => {
                    let _ = answer.send(Ok(self.adopt(record)));
                }
                Ask::StoredAgent { id, answer } => {
                    let _ = answer.send(self.stored_agent(&id));
                }
                Ask::PastLedger {
                    plan,
                    after,
                    limit,
                    answer,
                } => {
                    let _ = answer.send(self.past_ledger(&plan, after, limit));
                }
                Ask::Remove { session, answer } => {
                    let _ = answer.send(self.remove(&session));
                }
                Ask::Select {
                    session,
                    announce,
                    answer,
                } => {
                    let _ = answer.send(self.select(&session, announce));
                }
                Ask::Issue {
                    device_name,
                    scope,
                    ttl_seconds,
                    answer,
                } => {
                    let _ = answer.send(Ok(self.issue(&device_name, scope, ttl_seconds)));
                }
                Ask::Exchange {
                    code,
                    device_name,
                    answer,
                } => {
                    let _ = answer.send(Ok(self.exchange(&code, &device_name)));
                }
                Ask::Revoke { device_id, answer } => {
                    let _ = answer.send(self.revoke(&device_id));
                }
                Ask::PairedDeviceHistory { answer } => {
                    let history = crate::kept::rows::<Device>(
                        self.store.as_mut(),
                        DEVICES,
                        &self.works.left_out,
                        &self.works.log,
                    )
                    .map(|rows| {
                        rows.read
                            .into_iter()
                            .map(|(_, device)| device.public())
                            .collect()
                    })
                    .map_err(|why| Unavailable::new(why.to_string()));
                    let _ = answer.send(history);
                }
                Ask::ComputerJobs { answer } => {
                    let _ = answer.send(Ok(self.computer_jobs.list()));
                }
                Ask::ComputerJob { id, answer } => {
                    let _ = answer.send(Ok(self.computer_jobs.get(&id)));
                }
                Ask::WatchComputerJob {
                    id,
                    generation,
                    answer,
                } => {
                    let _ = answer.send(Ok(self.computer_jobs.subscribe(id, generation)));
                }
                Ask::ChangeComputerJob {
                    command,
                    writes,
                    answer,
                } => {
                    let has_writes = !writes.is_empty();
                    let touches_janitors =
                        writes.iter().any(|(table, _, _)| table == "kept.janitors");
                    let result = self.change_computer_job(command, writes);
                    if matches!(result, Ok(Ok(_))) {
                        self.epochs.computer_jobs.fetch_add(1, Ordering::Release);
                        if has_writes {
                            self.epochs.kept.fetch_add(1, Ordering::Release);
                        }
                        if touches_janitors {
                            self.epochs.janitors_kept.fetch_add(1, Ordering::Release);
                        }
                    }
                    let _ = answer.send(result);
                }
                Ask::ClaimJob {
                    job_id,
                    agent_id,
                    answer,
                } => {
                    let _ = answer.send(self.claim_job(job_id, agent_id));
                }
                Ask::JobOwner { job_id, answer } => {
                    let mut owner = self.jobs.get(&job_id).cloned();
                    // The agent commits provider jobs autonomously. Recover
                    // their directory entry from the published committed book.
                    if owner.is_none() && job_id.starts_with("claude-task:") {
                        owner = self
                            .members
                            .iter()
                            .find(|m| m.agent.view().provider_mirrors.contains_key(&job_id))
                            .map(|m| m.record.agent_id.clone());
                        if let Some(id) = &owner {
                            self.jobs.insert(job_id, id.clone());
                        }
                    }
                    let _ = answer.send(Ok(owner));
                }
                Ask::PushRegister {
                    registration,
                    answer,
                } => {
                    let _ = answer.send(self.push_register(&registration));
                }
                Ask::PushDisable {
                    token,
                    owner,
                    only_owner,
                    answer,
                } => {
                    let _ = answer.send(self.push_disable(&token, &owner, only_owner.as_deref()));
                }
                Ask::Pushed { token, outcome } => self.pushed(&token, outcome),
                Ask::PersonaWrite {
                    original,
                    said,
                    fetched,
                    announce,
                    answer,
                } => {
                    let written =
                        self.persona_write(original.as_deref(), &said, &fetched, announce);
                    let _ = answer.send(written);
                }
                Ask::PictureMade {
                    persona_id,
                    picture,
                    answer,
                } => {
                    let result = self.picture_made(&persona_id, &picture);
                    if result.is_ok() {
                        self.epochs.computer_jobs.fetch_add(1, Ordering::Release);
                    }
                    let _ = answer.send(result);
                }
                Ask::PortraitStatus { id, answer } => {
                    let _ = answer.send(Ok((self.computer_jobs.get(&id), self.portrait_count())));
                }
                Ask::BeginPortraits { agent, answer } => {
                    let result = self.begin_portraits(&agent);
                    if result.is_ok() {
                        self.epochs.computer_jobs.fetch_add(1, Ordering::Release);
                    }
                    let _ = answer.send(result);
                }
                Ask::AcceptPortraits {
                    id,
                    generation,
                    publication,
                    bytes,
                    answer,
                } => {
                    let result = self.accept_portraits(&id, generation, &publication, bytes);
                    if result.is_ok() {
                        self.epochs.computer_jobs.fetch_add(1, Ordering::Release);
                    }
                    let _ = answer.send(result);
                }
                Ask::PersonaRemove { name, answer } => {
                    let _ = answer.send(self.persona_remove(&name));
                }
                Ask::VoiceMigration { view, mode, answer } => {
                    let result = self.migrate_voices(*view, mode);
                    let _ = answer.send(Ok(result));
                }
                Ask::Set { settings, answer } => {
                    let _ = answer.send(Ok(self.set(settings)));
                }
                Ask::SetCoordination {
                    chat,
                    choice,
                    answer,
                } => {
                    let _ = answer.send(self.set_coordination(chat, choice));
                }
                Ask::SetChatView {
                    agent,
                    session,
                    view,
                    answer,
                } => {
                    let _ = answer.send(self.set_chat_view(&agent, &session, view));
                }
                Ask::Keep {
                    kind,
                    key,
                    value,
                    answer,
                } => {
                    let is_delete = value.is_none();
                    let result = self.keep(kind, &key, value);
                    let ok = result.is_ok();
                    let _ = answer.send(Ok(result));
                    if ok && is_delete {
                        pending_deletes = pending_deletes.saturating_add(1);
                        if pending_deletes >= BULK_DELETE_MAINTAIN_THRESHOLD {
                            initial_maintain_done = true;
                            maintained = Instant::now();
                            pending_deletes = 0;
                            let _ = self.store.maintain();
                        }
                    }
                }
                Ask::AppendVoice { rows, answer } => {
                    let result = self.append_voice(rows);
                    if let Some(answer) = answer {
                        let _ = answer.send(result);
                    } else if let Err(error) = result {
                        self.works.log.unkept("voice-events", &error.0);
                    }
                }
                Ask::KeepTogether { writes, answer } => {
                    let touches_janitors =
                        writes.iter().any(|(table, _, _)| table == "kept.janitors");
                    let deleted_count = writes
                        .iter()
                        .filter(|(_, _, value)| value.is_none())
                        .count();
                    let result = self
                        .store
                        .put_together(&writes)
                        .map_err(|e| Unavailable::new(e.to_string()));
                    let ok = result.is_ok();
                    if ok {
                        self.epochs.kept.fetch_add(1, Ordering::Release);
                        if touches_janitors {
                            self.epochs.janitors_kept.fetch_add(1, Ordering::Release);
                        }
                    }
                    let _ = answer.send(Ok(result));
                    if ok && deleted_count > 0 {
                        pending_deletes = pending_deletes.saturating_add(deleted_count);
                        if pending_deletes >= BULK_DELETE_MAINTAIN_THRESHOLD {
                            initial_maintain_done = true;
                            maintained = Instant::now();
                            pending_deletes = 0;
                            let _ = self.store.maintain();
                        }
                    }
                }
                Ask::OpeningAudio {
                    agent,
                    turn,
                    answer,
                } => {
                    let result = read_opening_audio(self.store.as_ref(), &agent, turn)
                        .map_err(|e| Unavailable::new(e.to_string()));
                    let _ = answer.send(Ok(result));
                }
                Ask::Kept { kind, key, answer } => {
                    let _ = answer.send(Ok(self.kept(kind, key.as_deref())));
                }
                Ask::Judged { kind, key, answer } => {
                    let (left, log) = (&self.works.left_out, &self.works.log);
                    let found =
                        crate::kept::judged(self.store.as_mut(), &shelf(kind), &key, left, log);
                    let _ = answer.send(Ok(found.map_err(|e| Unavailable::new(e.to_string()))));
                }
                Ask::Listed {
                    kind,
                    as_type,
                    answer,
                } => {
                    let (left, log) = (&self.works.left_out, &self.works.log);
                    let table = shelf(kind);
                    let store = self.store.as_mut();
                    let listed = match as_type {
                        Some(as_type) => crate::kept::listed_as(store, &table, as_type, left, log),
                        None => crate::kept::listed(store, &table, left, log),
                    };
                    let _ = answer.send(Ok(listed.map_err(|e| Unavailable::new(e.to_string()))));
                }
                Ask::Maintain { answer } => {
                    initial_maintain_done = true;
                    maintained = Instant::now();
                    pending_deletes = 0;
                    let result = self
                        .store
                        .maintain()
                        .map_err(|e| Unavailable::new(e.to_string()));
                    let _ = answer.send(result);
                }
            }
        }
    }

    fn keep(&mut self, kind: &str, key: &str, value: Option<Vec<u8>>) -> Result<(), Unavailable> {
        let table = shelf(kind);
        let done = match value {
            Some(value) => self.store.put(&table, key, &value),
            None => self.store.delete(&table, key).map(|_| ()),
        };
        done.map(|()| {
            self.epochs.kept.fetch_add(1, Ordering::Release);
            if kind == "janitors" {
                self.epochs.janitors_kept.fetch_add(1, Ordering::Release);
            }
        })
        .map_err(|error| Unavailable::new(error.to_string()))
    }

    fn kept(&self, kind: &str, key: Option<&str>) -> Result<Left, Unavailable> {
        let table = shelf(kind);
        let found = match key {
            Some(key) => self.store.get(&table, key).map(|value| {
                let value = value.map(|value| (key.to_string(), value));
                value.into_iter().collect::<Left>()
            }),
            None => self.store.list(&table),
        };
        let found = found.map_err(|error| Unavailable::new(error.to_string()))?;
        // What the judge holds is no desk's (`kept.rs`): a row left out, until the owner repairs
        // or deletes it, and a copy set aside, known by the count and not by its name.
        let left = &self.works.left_out;
        Ok(found
            .into_iter()
            .filter(|(key, _)| !left.is_left_out(&table, key))
            .collect())
    }

    fn claim_job(
        &mut self,
        job_id: String,
        agent_id: String,
    ) -> Result<Result<(), JobOwner>, Unavailable> {
        if self.computer_jobs.contains(&job_id) {
            return Ok(Err(JobOwner::Computer));
        }
        match self.jobs.get(&job_id) {
            Some(owner) if *owner != agent_id => Ok(Err(JobOwner::Agent(owner.clone()))),
            Some(_) => Ok(Ok(())),
            None => {
                self.store
                    .put(JOBS, &job_id, agent_id.as_bytes())
                    .map_err(|error| Unavailable::new(error.to_string()))?;
                self.jobs.insert(job_id, agent_id);
                Ok(Ok(()))
            }
        }
    }

    fn append_voice(&mut self, rows: Vec<serde_json::Value>) -> Result<usize, Unavailable> {
        if rows.is_empty() {
            return Ok(0);
        }
        // The high-water mark is committed with the batch. A failed write consumes no IDs,
        // and a restart never reads the owner's transcripts just to discover the next one.
        let cursor = shelf("voice-event-sequence");
        let table = shelf("voice-events");
        // Judged as it is read (`kept.rs`): one that is not eight bytes is moved aside, and the
        // sequence is not begun anew over the events it numbered.
        let (left, log) = (&self.works.left_out, &self.works.log);
        let found = crate::kept::judged(self.store.as_mut(), &cursor, "last", left, log)
            .map_err(|e| Unavailable::new(e.to_string()))?;
        let mut last = match found {
            crate::kept::Found::Absent => 0,
            crate::kept::Found::Read(bytes) => u64::from_be_bytes(
                bytes
                    .try_into()
                    .map_err(|_| Unavailable::new("invalid voice event sequence".into()))?,
            ),
            crate::kept::Found::Unfit => {
                return Err(Unavailable::new("invalid voice event sequence".into()));
            }
        };
        let count = rows.len();
        let mut writes = Vec::with_capacity(count + 1);
        for mut row in rows {
            last = last
                .checked_add(1)
                .ok_or_else(|| Unavailable::new("voice event sequence exhausted".into()))?;
            row["event_id"] = serde_json::json!(last);
            let bytes = serde_json::to_vec(&row)
                .map_err(|_| Unavailable::new("cannot encode voice event".into()))?;
            writes.push((table.clone(), format!("{last:020}"), Some(bytes)));
        }
        writes.push((cursor, "last".into(), Some(last.to_be_bytes().to_vec())));
        self.store
            .put_together(&writes)
            .map_err(|e| Unavailable::new(e.to_string()))?;
        Ok(count)
    }

    fn now_ms(&self) -> i64 {
        self.works.clock.now_ms()
    }

    fn publish(&self) {
        let settings = Arc::new(self.settings.clone());
        // The one that works out what agents' tools are told reads the same settings.
        self.works.telling.settings_are(settings.clone());
        let (roster, janitors, oracle_internal) = apart(&self.members);
        self.directory.send_replace(Arc::new(Directory {
            launch_usage: self.launch_usage.clone(),
            cwd_owners: self.cwd_owners.clone(),
            members: roster,
            janitors,
            oracle_internal,
            focus: self.focus.clone(),
            devices: self.devices.clone(),
            push: Arc::new(self.push.clone()),
            legacy_peers: self.legacy_peers.clone(),
            settings,
            coordination: crate::hidden_coordination::Roster::of(
                &self.settings,
                self.members.iter().map(|member| &member.record),
            ),
            personas: self.book.clone(),
            gone: Arc::new(self.gone.clone()),
            index: OnceLock::new(),
        }));
        self.epochs.directory.fetch_add(1, Ordering::Release);
    }

    fn voice_pool_settings(&self) -> toml::Table {
        let mut file = crate::owner::OwnerFile::new(self.works.config.speech_keys.clone())
            .read()
            .unwrap_or_default();
        crate::owner::apply_speech_settings(&mut file, |key| {
            self.settings.get(key).map(String::as_str)
        });
        file
    }

    /// The assignment and the write run in the same fleet turn.
    fn assigned_voice(
        &self,
        file: &toml::Table,
        owner: &Owner<'_>,
        name: &str,
        stored: &str,
        catalogue: &VoiceCatalogue,
        parent: Option<&AgentRecord>,
    ) -> String {
        let host = clarp_kernel::voice_profile::HostView {
            voices: crate::owner::voices(file),
            agent_languages: languages::languages(
                self.settings
                    .get(languages::AGENT_LANGUAGES_KEY)
                    .map(String::as_str),
            ),
            language: languages::selected(
                self.settings
                    .get(languages::LANGUAGE_KEY)
                    .map(String::as_str),
                &self.works.config.speech_language,
            ),
            ..Default::default()
        };
        let configured = crate::owner::cartesia_pool(file);
        let pool = clarp_kernel::voice_pool::Pool {
            host: &host,
            configured_cartesia: &configured,
            catalogue,
            roster: owner.roster,
        };
        fn voice_of(record: &AgentRecord) -> clarp_kernel::voice_pool::User<'_> {
            clarp_kernel::voice_pool::User {
                name: &record.persona,
                stored: &record.voice_id,
                builtin: false,
                archived: record.archived_at_ms.is_some(),
                agent_id: Some(&record.agent_id),
                created_at_ms: record.created_at_ms,
            }
        }
        let inherited = parent.map(|parent| pool.inherited(name, stored, &voice_of(parent)));
        let contacts = self.book.listed(owner);
        let resting: Vec<_> = self
            .held
            .iter()
            .filter_map(|held| self.stored_agent(&held.agent_id).ok().flatten())
            .filter(|record| record.deleted_at_ms.is_none())
            .collect();
        let agents = self
            .members
            .iter()
            .map(|member| &member.record)
            .chain(&resting)
            .filter(|record| !record.is_janitor)
            .map(voice_of);
        let contacts = contacts
            .iter()
            .map(|contact| clarp_kernel::voice_pool::User {
                name: contact["name"].as_str().unwrap_or(""),
                stored: contact["voice_id"].as_str().unwrap_or(""),
                builtin: contact["builtin"] == true,
                archived: false,
                agent_id: None,
                created_at_ms: self.book.created_at(contact["id"].as_str().unwrap_or("")),
            });
        let users: Vec<_> = agents.chain(contacts).collect();
        let assigned = pool.assign(name, inherited.as_deref().unwrap_or(stored), &users, || {
            self.members
                .iter()
                .filter(|member| !member.record.is_janitor)
                .filter_map(|member| {
                    let view = member.agent.view();
                    let newest = view
                        .speech
                        .lines()
                        .iter()
                        .filter_map(|line| line.clip_id)
                        .max()
                        .and_then(|id| i64::try_from(id).ok())?;
                    Some((member.record.agent_id.clone(), newest))
                })
                .collect()
        });
        if let Some(note) = assigned.catalogue_miss {
            eprintln!(
                "voicePoolNoCatalogueVoice provider=cartesia language={} eligible=0 total={}",
                note.language, note.total
            );
        }
        for note in assigned.exhausted {
            eprintln!(
                "voicePoolExhausted provider={} pool={} reused={} archived_only={} last_used_ms={} shared_by={}",
                note.provider,
                note.size,
                note.reused,
                if note.archived_only { "True" } else { "False" },
                note.last_used_ms,
                note.shared_by
            );
        }
        assigned.stored
    }

    /// The owner makes a persona, or changes one. What is kept is written before anybody
    /// is told: the picture first, then what names it.
    fn persona_write(
        &mut self,
        original: Option<&str>,
        said: &PersonaSaid,
        fetched: &VoiceCatalogue,
        announce: bool,
    ) -> Result<Result<serde_json::Value, String>, Unavailable> {
        let file = self.voice_pool_settings();
        let [roster, cartesia, gemini] = crate::owner::personas(&file);
        let owner = Owner {
            roster: &roster,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let name = personas::named(&said.name).unwrap_or_else(|| said.name.clone());
        let fill = |voice: &str| self.assigned_voice(&file, &owner, &name, voice, fetched, None);
        let voice_id = if let Some(original) = original {
            self.book
                .named(&owner, original)
                .filter(|row| row["builtin"] != true)
                .map_or_else(String::new, |current| {
                    clarp_kernel::voice_pool::contact_voice_edit(
                        current["voice_id"].as_str().unwrap_or(""),
                        &said.voice_id,
                        said.base_voice_id.as_deref(),
                        fill,
                    )
                })
        } else {
            fill(&said.voice_id)
        };
        let wanted = Wanted {
            name: &said.name,
            voice_id: &voice_id,
            avatar_symbol: &said.avatar_symbol,
            personality: &said.personality,
            picture: &said.picture,
        };
        let mut book = (*self.book).clone();
        let changed = match original {
            None => {
                let id = format!("persona-{}", ids::hex(8));
                book.create(&owner, &wanted, (&id, ""), self.now_ms())
            }
            Some(original) => book.update(&owner, original, &wanted, ""),
        };
        let change = match changed {
            Ok(change) => change,
            Err(why) => return Ok(Err(why)),
        };
        let failed = |error: clarp_ports::kv::StoreError| Unavailable::new(error.to_string());
        let (table, id, kept, digest) = match &change.kept {
            Kept::Made(made) => (
                PERSONAS,
                &made.persona_id,
                serde_json::to_vec(made),
                &made.avatar,
            ),
            Kept::Look(look) => (
                LOOKS,
                &look.persona_id,
                serde_json::to_vec(look),
                &look.avatar,
            ),
        };
        if let (Some(bytes), Some(digest)) = (&change.picture, digest) {
            let name = picture_name(digest);
            self.works.blobs.put(&name, bytes).map_err(failed)?;
        }
        let kept = kept.map_err(|error| Unavailable::new(error.to_string()))?;
        self.store.put(table, id, &kept).map_err(failed)?;
        let told = book.told(&owner, &change.kept);
        self.book = Arc::new(book);
        self.publish();
        let kind = if original.is_none() {
            "persona-created"
        } else {
            "persona-updated"
        };
        if announce {
            self.works
                .hub
                .publish(wire::roster_personas(kind), self.now_ms());
        }
        Ok(Ok(told))
    }

    /// A picture made for a contact, kept in this turn: on the contact where it is still the
    /// owner's own and has neither picture nor symbol (looked at again now: one may have come
    /// meanwhile, `generate_for_persona`), and on every agent that goes by its name with
    /// neither of its own (`agents.sync_contact_avatar`). The apps are told the contact
    /// changed, with its name.
    fn picture_made(
        &mut self,
        persona_id: &str,
        picture: &[u8],
    ) -> Result<Option<String>, Unavailable> {
        let listed = self.personas_listed();
        let Some(persona) = listed
            .iter()
            .find(|persona| persona["id"] == persona_id && persona["builtin"] == false)
        else {
            return Ok(None);
        };
        let text = |key: &str| persona[key].as_str().unwrap_or("").to_string();
        if !text("avatar_url").is_empty() || !text("avatar_symbol").is_empty() {
            return Ok(None);
        }
        let name = text("name");
        // The picture alone changes (`personas.update_avatar`): kept under its digest, and the
        // contact's record with that digest and nothing else of it written again.
        let Ok(Some((bytes, made_digest))) =
            personas::picture(&clarp_kernel::python::b64encode(picture))
        else {
            return Ok(None);
        };
        let [named, cartesia, gemini] = self.works.telling.owner_tables();
        let owner = Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let mut book = (*self.book).clone();
        let Some(made) = book.set_picture(&owner, persona_id, &made_digest) else {
            return Ok(None);
        };
        let failed = |error: clarp_ports::kv::StoreError| Unavailable::new(error.to_string());
        self.works
            .blobs
            .put(&picture_name(&made_digest), &bytes)
            .map_err(failed)?;
        let kept =
            serde_json::to_vec(&made).map_err(|error| Unavailable::new(error.to_string()))?;
        self.store
            .put(PERSONAS, persona_id, &kept)
            .map_err(failed)?;
        self.book = Arc::new(book);
        self.publish();
        let digest = Some(made_digest);
        let bare: Vec<usize> = (0..self.members.len())
            .filter(|at| {
                let record = &self.members[*at].record;
                !record.is_janitor
                    && self.members[*at].agent.accepting_work().is_ok()
                    && record.avatar.is_none()
                    && record.avatar_symbol.is_empty()
                    && record.persona.eq_ignore_ascii_case(&name)
            })
            .collect();
        for at in bare {
            let mut record = self.members[at].record.clone();
            record.avatar.clone_from(&digest);
            let (took, _taken) = oneshot::channel();
            self.replace(at, record, took)?;
        }
        self.works
            .hub
            .publish(wire::roster_persona_updated(&name), self.now_ms());
        Ok(Some(name))
    }

    /// The owner removes a persona of his own. Its picture stays where it is kept: an agent
    /// that was made as that persona may still wear it.
    fn persona_remove(&mut self, name: &str) -> Result<PersonaRemoval, Unavailable> {
        let [roster, cartesia, gemini] = self.works.telling.owner_tables();
        let owner = Owner {
            roster: &roster,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let mut book = (*self.book).clone();
        let Some(made) = book.delete(&owner, name) else {
            return Ok(PersonaRemoval::Missing);
        };
        if self.owner_of_name(&made.name, "").is_some() {
            return Ok(PersonaRemoval::InUse);
        }
        self.store
            .delete(PERSONAS, &made.persona_id)
            .map_err(|error| Unavailable::new(error.to_string()))?;
        self.book = Arc::new(book);
        self.publish();
        self.works
            .hub
            .publish(wire::roster_personas("persona-deleted"), self.now_ms());
        Ok(PersonaRemoval::Removed)
    }

    /// Writes settings and publishes them. Only what has a dot in its key is a setting.
    fn set(&mut self, settings: Vec<(String, String)>) -> Result<(), Unavailable> {
        let mut writes = Vec::with_capacity(settings.len());
        for (key, text) in &settings {
            if !key.contains('.') {
                return Err(Unavailable::new(format!("`{key}` is no setting")));
            }
            writes.push((
                SETTINGS.to_string(),
                key.clone(),
                Some(text.as_bytes().to_vec()),
            ));
        }
        self.store
            .put_together(&writes)
            .map_err(|error| Unavailable::new(error.to_string()))?;
        use clarp_kernel::while_busy::{KEY, WhileBusy};
        let before = WhileBusy::stored(self.settings.get(KEY).map(String::as_str));
        self.settings.extend(settings);
        let after = WhileBusy::stored(self.settings.get(KEY).map(String::as_str));
        self.publish();
        if after != before {
            self.works.hub.publish(
                serde_json::json!({"type": crate::send_settings::CHANGED, "while_busy": after.name()}),
                self.now_ms(),
            );
            // Whether the owner's Send waits for a running turn follows the setting: every
            // agent's availability is looked at again (`availability::OwnerWaits::under`).
            for member in &self.members {
                self.works.hub.availability_moved(&member.record.agent_id);
            }
        }
        Ok(())
    }

    fn set_coordination(
        &mut self,
        chat: Option<(String, String)>,
        choice: Option<clarp_kernel::hidden_coordination::Visibility>,
    ) -> Result<clarp_kernel::hidden_coordination::Visibility, Unavailable> {
        use clarp_kernel::hidden_coordination::{self as rules, Visibility};
        let (key, at) = if let Some((id, _)) = &chat {
            let Some(at) = self.place_of(id) else {
                return Err(Unavailable::new("no such agent".to_owned()));
            };
            (rules::chat_key(id), Some(at))
        } else {
            (rules::GLOBAL_KEY.to_owned(), None)
        };
        self.set(vec![(key, choice.map_or("", Visibility::word).to_owned())])?;
        for member in &self.members {
            if chat
                .as_ref()
                .is_none_or(|(id, _)| *id == member.record.agent_id)
            {
                member.agent.refresh_telling();
            }
        }
        // What the chat shows now: the choice made, or what holds for it without one.
        let effective = choice.unwrap_or_else(|| match at {
            Some(at) => {
                crate::hidden_coordination::chat_choices(&self.settings, &self.members[at].record).0
            }
            None => self
                .settings
                .get(rules::GLOBAL_KEY)
                .and_then(|value| Visibility::read(value))
                .unwrap_or_default(),
        });
        let told = |session: Option<&str>, visibility: Visibility| {
            let mut event = serde_json::json!({"type": "agent-roster", "kind": rules::ROSTER_KIND,
                                   "coordination_visibility": visibility});
            if let Some(session) = session {
                event["session"] = serde_json::json!(session);
            }
            event
        };
        let now = self.now_ms();
        let session = chat.as_ref().map(|(_, session)| session.as_str());
        self.works.hub.publish(told(session, effective), now);
        // An app sets every chat without a choice of its own to the Host's new value. A chat
        // that does not follow it (a helper's own) is told its value right after, so no app
        // shows it under the Host's.
        if chat.is_none() {
            for member in &self.members {
                let (default, own) =
                    crate::hidden_coordination::chat_choices(&self.settings, &member.record);
                if own.is_none() && default != effective {
                    let event = told(Some(&member.record.session), default);
                    self.works.hub.publish(event, now);
                }
            }
        }
        Ok(effective)
    }

    fn set_chat_view(
        &mut self,
        agent: &str,
        session: &str,
        view: clarp_kernel::chat_view::View,
    ) -> Result<bool, Unavailable> {
        if self.place_of_any(agent).is_none() {
            return Ok(false);
        }
        self.set(vec![(
            clarp_kernel::chat_view::setting_key(agent),
            view.word().to_owned(),
        )])?;
        self.works.hub.publish(
            serde_json::json!({
                "type": "agent-roster", "kind": "chat_view", "session": session, "chat_view": view
            }),
            self.now_ms(),
        );
        Ok(true)
    }

    /// Keeps rows of the push register as a change left them, and publishes the register.
    fn keep_push(&mut self, changed: &[PushRow]) -> Result<(), Unavailable> {
        if !changed.is_empty() {
            let writes = changed
                .iter()
                .map(|row| {
                    let stored = serde_json::to_vec(row)
                        .map_err(|error| Unavailable::new(error.to_string()))?;
                    Ok((PUSH.to_owned(), row.token.clone(), Some(stored)))
                })
                .collect::<Result<Vec<_>, Unavailable>>()?;
            self.store
                .put_together(&writes)
                .map_err(|error| Unavailable::new(error.to_string()))?;
            self.push.apply(changed);
            self.publish();
        }
        Ok(())
    }

    fn push_register(
        &mut self,
        asked: &PushRegistration,
    ) -> Result<Result<(), devices::Refused>, Unavailable> {
        // A phone already registered under this pairing can retry without rewriting
        // its row. A new pairing must still pass through the ownership transfer.
        if !asked.owner.is_empty()
            && asked.platform.trim() == "ios"
            && devices::provider_for("ios", &asked.provider) == "apns"
        {
            let token = devices::canonical_token(&asked.token);
            if self.push.row(&token).is_some_and(|row| {
                row.principal == asked.owner
                    && row.disabled_at.is_none()
                    && row.platform == "ios"
                    && (row.provider == "apns" || row.provider.is_empty())
            }) {
                return Ok(Ok(()));
            }
        }
        let registered = self.push.register(
            &devices::Registration {
                token: &asked.token,
                session: &asked.session,
                environment: &asked.environment,
                platform: &asked.platform,
                base_url: &asked.base_url,
                push_grant: &asked.push_grant,
                owner: &asked.owner,
                provider: &asked.provider,
                modes: &asked.modes,
            },
            self.works.clock.now_ms(),
        );
        match registered {
            Ok(changed) => {
                let previous: BTreeSet<_> = changed
                    .iter()
                    .filter_map(|row| {
                        let old = self.push.row(&row.token)?;
                        (!old.principal.is_empty() && old.principal != row.principal)
                            .then(|| old.principal.clone())
                    })
                    .collect();
                self.keep_push(&changed)?;
                for old in previous {
                    let valid = can_receive(&self.devices, &old);
                    eprintln!(
                        "clarp-host: deviceTokenOwnerTransferred from={old} to={} previous_valid={valid}",
                        asked.owner
                    );
                }
                Ok(Ok(()))
            }
            Err(why) => Ok(Err(why)),
        }
    }

    fn push_disable(
        &mut self,
        token: &str,
        owner: &str,
        only_owner: Option<&str>,
    ) -> Result<Result<usize, devices::Refused>, Unavailable> {
        match self.push.disable(token, owner, only_owner, self.now_ms()) {
            Ok(changed) => self.keep_push(&changed).map(|()| Ok(changed.len())),
            Err(why) => Ok(Err(why)),
        }
    }

    fn pushed(&mut self, token: &str, outcome: Pushed) {
        let now = self.now_ms();
        let changed = match outcome {
            Pushed::Sent => self.push.pushed(token, now),
            Pushed::Dead => self.push.dead(token, now),
            Pushed::GrantRevoked => self.push.grant_revoked(token),
        };
        if let Some(row) = changed
            && let Err(why) = self.keep_push(&[row])
        {
            eprintln!(
                "clarp-host: what became of a push could not be kept: {}",
                why.0
            );
        }
    }

    fn tell_roster(&self, kind: &str, session: &str) {
        self.works
            .hub
            .publish(wire::roster(kind, session), self.now_ms());
    }

    fn taken(&self, session: &str) -> bool {
        let reserved = session == clarp_kernel::oracle::INTERNAL_PRIMARY_SESSION;
        let held = self.held.iter().any(|name| name.session == session);
        reserved
            || held
            || self
                .members
                .iter()
                .any(|member| member.record.session == session)
    }

    /// The agent that has this name, when it is not `except`.
    /// Every persona as the pool reads it, and every member of the fleet as a wearer: what
    /// a contact is chosen against, as they stand in this turn.
    fn personas_listed(&self) -> Vec<serde_json::Value> {
        let [named, cartesia, gemini] = self.works.telling.owner_tables();
        self.book.listed(&Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        })
    }

    /// The contact of a launch that asked for one (`agent_spec`, `NeedsContact`): the first
    /// free contact of its tool's pool, or one minted for it, which is written now.
    fn contact_of_launch(
        &mut self,
        backend: &str,
        mint: bool,
        catalogue: &VoiceCatalogue,
    ) -> Result<String, NotMade> {
        let pooled = {
            let personas = self.personas_listed();
            let contacts = crate::contacts::contacts_of(&personas);
            let wearers = self.wearers();
            let pool = clarp_kernel::contacts::pool(&contacts, &wearers, backend, "");
            pool.first().map(|name| (*name).to_string())
        };
        if !mint && let Some(name) = pooled {
            return Ok(name);
        }
        match self.mint_contact(backend, catalogue) {
            Ok(Some(name)) => Ok(name),
            Ok(None) => Err(Told::new(409, "contact_pool_empty", "contact_pool_empty").into()),
            Err(why) => Err(NotMade::Refused(why.0)),
        }
    }

    fn anonymous_name(&self, backend: &str) -> String {
        let label = match backend {
            "codex" => "Codex",
            "claude" => "Claude",
            "grok" => "Grok",
            "agy" | "agy-acp" => "AGY",
            "opencode" => "OpenCode",
            "deepseek" => "DeepSeek",
            other => other,
        };
        let contacts = self.personas_listed();
        loop {
            let candidate = format!("{label}-{}", ids::hex(2));
            if self.owner_of_name(&candidate, "").is_none()
                && !contacts.iter().any(|contact| {
                    contact["name"]
                        .as_str()
                        .is_some_and(|name| personas::same(name, &candidate))
                })
            {
                return candidate;
            }
        }
    }

    /// The contact `POST /agent-assign` gives the member at `at` with `auto`
    /// (`contact_assignment.assign_contact`): `None` where none could be minted.
    fn contact_of_assignment(
        &mut self,
        at: usize,
        fetched: &VoiceCatalogue,
    ) -> Result<Option<String>, Unavailable> {
        let record = self.members[at].record.clone();
        let decided = {
            let personas = self.personas_listed();
            let contacts = crate::contacts::contacts_of(&personas);
            let wearers = self.wearers();
            let agent = clarp_kernel::contacts::Assignee {
                agent_id: &record.agent_id,
                persona: &record.persona,
                backend: &record.backend,
                janitor: record.is_janitor,
            };
            clarp_kernel::contacts::assign("auto", None, Some(agent), &contacts, &wearers)
        };
        match decided {
            Ok(clarp_kernel::contacts::Assigned::Take(name)) => Ok(Some(name)),
            Ok(clarp_kernel::contacts::Assigned::Mint) => {
                self.mint_contact(&record.backend, fetched)
            }
            _ => Ok(None),
        }
    }

    /// A contact minted for an agent of a tool (`contact_minting.mint_contact`): a persona of
    /// the owner's with its tier's first free name, a voice nobody speaks with and the tier's
    /// way of speaking for that name, written now, without telling the apps the personas
    /// changed. Its name; `None` where none was made.
    fn mint_contact(
        &mut self,
        backend: &str,
        fetched: &VoiceCatalogue,
    ) -> Result<Option<String>, Unavailable> {
        let personas = self.personas_listed();
        let existing: Vec<String> = personas
            .iter()
            .filter_map(|persona| persona["name"].as_str().map(str::to_string))
            .collect();
        // The names of agents the Host keeps and does not run are taken too.
        let occupied: Vec<String> = self
            .members
            .iter()
            .map(|member| member.record.persona.clone())
            .chain(self.held.iter().map(|kept| kept.persona.clone()))
            .collect();
        let Some((name, tier)) = clarp_kernel::contacts::given_name(backend, &occupied, &existing)
        else {
            return Ok(None);
        };
        let said = PersonaSaid {
            personality: clarp_kernel::contacts::personality(&name, tier).to_string(),
            name,
            ..PersonaSaid::default()
        };
        let made = self.persona_write(None, &said, fetched, false)?;
        Ok(made
            .ok()
            .and_then(|persona| persona["name"].as_str().map(str::to_string)))
    }

    /// Who wears which contact, as the pool reads it: every member, and every agent the Host
    /// keeps and does not run, whose contact is not given to another.
    fn wearers(&self) -> Vec<clarp_kernel::contacts::Wearer<'_>> {
        let mut wearers = crate::contacts::wearers_of(
            self.members
                .iter()
                .filter(|member| !member.record.is_oracle_internal)
                .map(|member| &member.record),
        );
        wearers.extend(self.held.iter().map(|kept| clarp_kernel::contacts::Wearer {
            agent_id: &kept.agent_id,
            persona: &kept.persona,
            voice_id: &kept.voice_id,
        }));
        wearers
    }

    /// Who has this name, when it is not `except`: its name and its session. An agent the Host
    /// keeps and does not run has its name too.
    fn owner_of_name(&self, name: &str, except: &str) -> Option<crate::kept::Name> {
        let running = self.members.iter().map(|member| &member.record);
        let mut running = running.filter(|record| {
            !record.is_oracle_internal
                && record.agent_id != except
                && roster::same_name(&record.persona, name)
        });
        let named = |record: &AgentRecord| crate::kept::Name {
            agent_id: record.agent_id.clone(),
            session: record.session.clone(),
            persona: record.persona.clone(),
            voice_id: record.voice_id.clone(),
        };
        running.next().map(named).or_else(|| {
            let held = self.held.iter();
            let mut held = held.filter(|kept| roster::same_name(&kept.persona, name));
            held.next().cloned()
        })
    }

    /// An agent started again in place, by the Python Host's rules for it
    /// (`policies/agent_spec.py`, with `replace_sid`): it has to have a name, be an agent
    /// of this Host and no janitor; what the request does not say stays as the agent has
    /// it; its name must be no other agent's. A tool this Host has not is refused, as for a
    /// new agent. With another tool the model it had is the old tool's and is not kept,
    /// and neither is an effort the new tool has not.
    fn start_again(
        &mut self,
        replaces: &str,
        request: CreateAgentRequest,
        dry: bool,
    ) -> Result<AgentRecord, NotMade> {
        let persona = request.name.trim().to_string();
        if persona.is_empty() {
            return Err(Told::new(400, "name required", "name required").into());
        }
        let by_session = |member: &Arc<Member>| member.record.session == replaces;
        let Some(at) = self.members.iter().position(by_session) else {
            let why = "no such agent to replace";
            return Err(Told::new(404, why, why).into());
        };
        let before = self.members[at].record.clone();
        self.members[at]
            .agent
            .accepting_work()
            .map_err(|why| Told::new(503, agent::REMOVING_CODE, why.0))?;
        if before.is_janitor {
            let why = "Janitors are managed from their maintenance configuration";
            return Err(Told::new(409, "janitor_managed", why).into());
        }
        let said = |said: &Option<String>| said.as_deref().map_or("", strip).to_string();
        let cwd = match said(&request.cwd) {
            asked if asked.is_empty() => before.cwd.clone(),
            asked => {
                let default_cwd = &self.works.config.default_cwd;
                let cwd = crate::config::requested_working_dir(
                    &asked,
                    &crate::config::home(),
                    default_cwd,
                )
                .ok_or_else(|| Told::new(400, "cwd_not_found", "cwd is not a directory"))?;
                cwd.display().to_string()
            }
        };
        let backend = match said(&request.backend) {
            asked if asked.is_empty() => before.backend.clone(),
            asked => asked,
        };
        let backend = clarp_backend::canonical_id(&backend).to_string();
        if clarp_backend::by_id(&backend).is_none() {
            return Err(format!("this Host has no backend named `{backend}`").into());
        }
        if let Some(owner) = self.owner_of_name(&persona, &before.agent_id) {
            return Err(NotMade::Occupied {
                owner: owner.persona.clone(),
                session: owner.session.clone(),
            });
        }
        let another_tool = backend != clarp_backend::canonical_id(&before.backend);
        let model = match &request.model {
            Some(model) => model.trim().to_string(),
            None if another_tool => String::new(),
            None => before.model.clone(),
        };
        let efforts = clarp_backend::efforts(&backend);
        let effort = match &request.effort {
            Some(asked) => match roster::effort(asked, efforts) {
                Some(effort) => effort,
                None => {
                    let why = "invalid effort for backend";
                    return Err(Told::new(400, why, why).into());
                }
            },
            None if efforts.contains(&before.effort.as_str()) => before.effort.clone(),
            None => String::new(),
        };
        crate::mcp::check(&backend, request.mcp_servers.as_deref())?;
        let or_kept = |asked: String, kept: &str| {
            if asked.is_empty() {
                kept.to_string()
            } else {
                asked
            }
        };
        let parent = said(&request.parent);
        let role = said(&request.role);
        let change_lineage = !parent.is_empty() || !role.is_empty();
        let role = if role.is_empty() {
            before.role()
        } else {
            &role
        };
        let Some(role) = helpers::parse_role(role) else {
            return Err(Told::new(400, "invalid_role", "role must be 'agent' or 'helper'").into());
        };
        let parent_agent_id = if parent.is_empty() {
            before.parent_agent_id.clone()
        } else {
            let Some(parent_at) = self.place_of(&parent) else {
                let why = format!("No live agent matches parent '{parent}'.");
                return Err(Told::new(404, "parent_not_found", why).into());
            };
            Some(self.members[parent_at].record.agent_id.clone())
        };
        if change_lineage {
            self.check_relaunch_lineage(&before.agent_id, parent_agent_id.as_deref(), role)?;
        }
        let given = creation_picture(&said(&request.avatar_base64))?;
        let file = self.voice_pool_settings();
        let [named, cartesia, gemini] = crate::owner::personas(&file);
        let owner = Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let definition = self.book.named(&owner, &persona);
        let presented = |request: &Option<String>, key: &str, most: usize, before: &str| {
            let Some(request) = request else {
                return before.to_string();
            };
            let inherited = definition
                .as_ref()
                .and_then(|row| row[key].as_str())
                .unwrap_or("");
            let selected = if strip(request).is_empty() {
                strip(inherited)
            } else {
                strip(request)
            };
            python::first(selected, most).to_string()
        };
        let imported_avatar = if request.avatar_path.is_some() {
            definition
                .as_ref()
                .and_then(|row| row["id"].as_str())
                .and_then(|id| self.book.picture_of(&owner, id))
        } else {
            before.avatar.clone()
        };
        let voice_id = said(&request.voice_id);
        let voice_id = if clarp_kernel::said::has_voice(Some(&voice_id)) {
            voice_id
        } else {
            or_kept(before.voice_id.clone(), &voice_id)
        };
        let voice_id = voice_or_contact(voice_id, definition.as_ref());
        self.check_creation_voice(
            &file,
            &persona,
            &voice_id,
            definition.as_ref(),
            Some(&before),
        )?;
        Self::check_creation_effort(&backend, &model, &effort, &file)?;
        let (codex_home, codex_provider, agy_home, agy_provider, cloud_speech) =
            bound_as(&request, &backend, Some(&before))?;
        let record = AgentRecord {
            persona,
            backend,
            cwd,
            model,
            effort,
            codex_home,
            codex_provider,
            agy_home,
            agy_provider,
            cloud_speech,
            mcp_servers: request.mcp_servers.or(before.mcp_servers.clone()),
            voice_id,
            parent_agent_id,
            role: if role == "agent" {
                String::new()
            } else {
                role.to_string()
            },
            // A chat that was a helper's stays one when the agent is launched again as another.
            helper_chat: before.is_helper_chat(),
            helper_state: if change_lineage {
                helpers::initial_state(role).map(str::to_string)
            } else {
                before.helper_state.clone()
            },
            helper_completed_at_ms: if change_lineage {
                None
            } else {
                before.helper_completed_at_ms
            },
            avatar: given
                .as_ref()
                .map(|(_, digest)| digest.clone())
                .or(imported_avatar),
            personality: presented(
                &request.personality,
                "personality",
                PERSONALITY_MOST,
                &before.personality,
            ),
            avatar_symbol: presented(
                &request.avatar_symbol,
                "avatar_symbol",
                personas::SYMBOL_MOST,
                &before.avatar_symbol,
            ),
            // A conversation of a new name: an app that kept the old one drops it.
            conversation_id: ids::uuid(),
            ..before.clone()
        };
        if dry {
            return Ok(record);
        }
        if let Some((bytes, digest)) = &given {
            self.works
                .blobs
                .put(&picture_name(digest), bytes)
                .map_err(|error| error.to_string())?;
        }
        let (took, _taken) = oneshot::channel();
        self.put_launch(&record)?;
        self.replaced(at, record.clone(), took);
        self.works
            .hub
            .publish(wire::roster_started_again(&record), self.now_ms());
        Ok(record)
    }

    fn check_creation_voice(
        &self,
        file: &toml::Table,
        persona: &str,
        voice_id: &str,
        definition: Option<&serde_json::Value>,
        before: Option<&AgentRecord>,
    ) -> Result<(), NotMade> {
        let Some(selected) = personas::cartesia_of(voice_id) else {
            return Ok(());
        };
        let settings = crate::owner::voices(file);
        let voice_of = |name: &str, voice: &str| {
            personas::cartesia_of(voice)
                .or_else(|| settings.cartesia_voice_for(name).map(str::to_owned))
        };
        let persona_voice = definition
            .and_then(|row| row["voice_id"].as_str())
            .unwrap_or("");
        if voice_of(persona, persona_voice).as_deref() == Some(selected.as_str())
            || before.is_some_and(|record| {
                voice_of(&record.persona, &record.voice_id).as_deref() == Some(selected.as_str())
            })
        {
            return Ok(());
        }
        if let Some(other) = self.members.iter().find(|member| {
            let record = &member.record;
            !record.is_janitor
                && before.is_none_or(|before| before.agent_id != record.agent_id)
                && voice_of(&record.persona, &record.voice_id).as_deref() == Some(selected.as_str())
        }) {
            let why = format!("That voice is already used by {}.", other.record.persona);
            return Err(Told::new(409, "voice_in_use", why).into());
        }
        Ok(())
    }

    fn check_creation_effort(
        backend: &str,
        model: &str,
        effort: &str,
        file: &toml::Table,
    ) -> Result<(), NotMade> {
        // Antigravity over ACP sets its effort as the conversation's thinking level, apart from
        // its model: only the `agy` card folds it into a model's name.
        if backend == "agy"
            && !effort.is_empty()
            && (!model.is_empty()
                || crate::owner::text_at(file, &["agents", "agy_model"]).is_some())
        {
            let why = "AGY model-specific effort compatibility is unknown";
            return Err(Told::new(400, why, why).into());
        }
        Ok(())
    }

    fn check_relaunch_lineage(
        &self,
        child: &str,
        parent: Option<&str>,
        role: &str,
    ) -> Result<(), NotMade> {
        let Some(parent) = parent else {
            return if role == "helper" {
                Err(Told::new(
                    400,
                    "helper_requires_parent",
                    "A helper needs a parent session.",
                )
                .into())
            } else {
                Ok(())
            };
        };
        let mut seen = HashSet::new();
        let mut chain = Vec::new();
        let mut next = Some(parent);
        while let Some(id) = next.filter(|id| seen.insert(*id)) {
            if id != parent {
                chain.push(id);
            }
            next = self
                .place_of_any(id)
                .and_then(|at| self.members[at].record.parent_agent_id.as_deref());
        }
        if let Some(code) = helpers::parent_refusal(child, parent, &chain) {
            let message = if code == "self_parent" {
                "An agent cannot be its own parent."
            } else {
                "That parent is already a descendant of this agent."
            };
            return Err(Told::new(409, code, message).into());
        }
        Ok(())
    }

    fn create(
        &mut self,
        mut request: CreateAgentRequest,
        forked: Option<String>,
        contact: Option<ContactAsked>,
        catalogue: &VoiceCatalogue,
    ) -> Result<AgentRecord, NotMade> {
        if let Some(backend) = request.backend.as_mut() {
            let canonical = clarp_backend::canonical_id(backend.trim());
            if canonical != backend.as_str() {
                *backend = canonical.to_owned();
            }
        }
        if let Some(parent) = request
            .parent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(at) = self.place_of(parent) {
                self.members[at]
                    .agent
                    .accepting_work()
                    .map_err(|why| Told::new(503, agent::REMOVING_CODE, why.0))?;
            }
            match self.has_delegated_ancestor(parent) {
                Ok(true) => {
                    return Err(Told::new(
                        409,
                        "a bookkeeping delegate does not start helpers or forks",
                        "a bookkeeping delegate does not start helpers or forks",
                    )
                    .into());
                }
                Ok(false) => {}
                Err(why) => {
                    let code = "delegation_unavailable";
                    return Err(Told::new(why.status().as_u16(), code, why.message()).into());
                }
            }
        }
        // The contact asked for in place of a name of its own: its name, and no session of
        // its own (`agent_spec`: the session asked for is dropped).
        if let Some(contact) = contact {
            let backend = request
                .backend
                .as_deref()
                .map(str::trim)
                .filter(|backend| !backend.is_empty())
                .unwrap_or("claude")
                .to_string();
            match contact {
                ContactAsked::Pool { mint } => {
                    request.name = self.contact_of_launch(&backend, mint, catalogue)?;
                    request.session = None;
                }
                ContactAsked::Anonymous => {
                    request.name = self.anonymous_name(&backend);
                    request.session = None;
                    request.voice_id = Some("{}".into());
                    request.personality = None;
                    request.avatar_symbol = None;
                }
            }
        }
        let was_forked = forked.is_some();
        let persona = request.name.trim().to_string();
        if persona.is_empty() {
            return Err(Told::new(400, "name required", "name required").into());
        }
        // Where it works: what was asked for, or this Host's own directory for agents.
        let asked = request.cwd.as_deref().unwrap_or("");
        let default_cwd = &self.works.config.default_cwd;
        let cwd = crate::config::requested_working_dir(asked, &crate::config::home(), default_cwd)
            .ok_or_else(|| Told::new(400, "cwd_not_found", "cwd is not a directory"))?;
        let cwd = cwd.display().to_string();
        // One agent has a name at a time: who is written to by name must be one agent.
        if let Some(owner) = self.owner_of_name(&persona, "") {
            return Err(NotMade::Occupied {
                owner: owner.persona.clone(),
                session: owner.session.clone(),
            });
        }
        // The session name that was asked for is the agent's when no agent has it.
        let asked: String = request
            .session
            .as_deref()
            .unwrap_or("")
            .trim()
            .chars()
            .filter(|c| c.is_alphanumeric() || "._-".contains(*c))
            .collect();
        let session = if asked.is_empty() || self.taken(&asked) {
            let base = ids::slug(&persona);
            let mut session = base.clone();
            while self.taken(&session) {
                session = format!("{base}-{}", ids::hex(2));
            }
            session
        } else {
            asked
        };
        let backend = request
            .backend
            .as_deref()
            .and_then(non_empty)
            .unwrap_or_else(|| "claude".to_string());
        if clarp_backend::by_id(&backend).is_none() {
            return Err(format!("this Host has no backend named `{backend}`").into());
        }
        let said_effort = request.effort.as_deref().unwrap_or("");
        let Some(effort) = roster::effort(said_effort, clarp_backend::efforts(&backend)) else {
            let why = "invalid effort for backend";
            return Err(Told::new(400, why, why).into());
        };
        crate::mcp::check(&backend, request.mcp_servers.as_deref())?;
        // Who makes it, and as what.
        let Some(role) = helpers::parse_role(request.role.as_deref().unwrap_or("")) else {
            let why = "role must be 'agent' or 'helper'";
            return Err(Told::new(400, "invalid_role", why).into());
        };
        let said_parent = request.parent.as_deref().unwrap_or("").trim();
        let parent_idx = match (said_parent, self.place_of(said_parent)) {
            ("", _) => None,
            (_, Some(at)) => Some(at),
            (_, None) => {
                let why = format!("No live agent matches parent '{said_parent}'.");
                return Err(Told::new(404, "parent_not_found", why).into());
            }
        };
        let parent_turn_id = parent_idx.and_then(|at| {
            let view = self.members[at].agent.view();
            view.status.live.as_ref().map(|live| {
                live.trace_id
                    .clone()
                    .unwrap_or_else(|| live.turn.0.to_string())
            })
        });
        let parent = parent_idx.map(|at| &self.members[at].record);
        if role == "helper" && parent.is_none() {
            let why = "A helper needs a parent session.";
            return Err(Told::new(400, "helper_requires_parent", why).into());
        }
        // Who it is made as: the persona of its name, built in or the owner's own. What the
        // request does not say of the agent is the persona's, and is written down with the
        // agent, so that it keeps it under another name.
        let file = self.voice_pool_settings();
        let [named, cartesia, gemini] = crate::owner::personas(&file);
        let owner = Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        let definition = self.book.named(&owner, &persona);
        let of_persona = |key: &str| {
            let persona = definition.as_ref();
            persona
                .and_then(|persona| persona[key].as_str())
                .unwrap_or("")
        };
        let asked = |said: &Option<String>| said.as_deref().map_or("", strip).to_string();
        let or_persona = |asked: String, key: &str, most: usize| {
            let chosen = if asked.is_empty() {
                strip(of_persona(key))
            } else {
                &asked
            };
            python::first(chosen, most).to_string()
        };
        let personality = or_persona(asked(&request.personality), "personality", PERSONALITY_MOST);
        let avatar_symbol = or_persona(
            asked(&request.avatar_symbol),
            "avatar_symbol",
            personas::SYMBOL_MOST,
        );
        let voice_id = voice_or_contact(asked(&request.voice_id), definition.as_ref());
        self.check_creation_voice(&file, &persona, &voice_id, definition.as_ref(), None)?;
        Self::check_creation_effort(
            &backend,
            request.model.as_deref().unwrap_or(""),
            &effort,
            &file,
        )?;
        // A helper of an agent bound to a provider of its own is given its words: it is bound
        // as its parent is (as a fork of it is), unless the request binds it itself.
        let inherits = request.codex_home.is_none()
            && request.codex_provider.is_none()
            && request.agy_home.is_none()
            && request.agy_provider.is_none();
        let (codex_home, codex_provider, agy_home, agy_provider, cloud_speech) =
            match parent.filter(|p| p.bound()) {
                Some(bound) if inherits => {
                    if bound.agy_bound() && !bound.codex_bound() {
                        if backend != clarp_backend::agy_acp::ID {
                            let why = format!(
                                "{} is bound to a model provider of its own, and its helpers run \
                                 on agy-acp on that provider: make it with backend agy-acp.",
                                bound.persona
                            );
                            return Err(Told::new(409, "own_provider", why).into());
                        }
                        let cloud_speech = request.cloud_speech.or(bound.cloud_speech);
                        (
                            String::new(),
                            String::new(),
                            bound.agy_home.clone(),
                            bound.agy_provider.clone(),
                            cloud_speech,
                        )
                    } else {
                        if backend != "codex" {
                            let why = format!(
                                "{} is bound to a model provider of its own, and its helpers run \
                                 on Codex on that provider: make it with backend codex.",
                                bound.persona
                            );
                            return Err(Told::new(409, "own_provider", why).into());
                        }
                        let cloud_speech = request.cloud_speech.or(bound.cloud_speech);
                        (
                            bound.codex_home.clone(),
                            bound.codex_provider.clone(),
                            String::new(),
                            String::new(),
                            cloud_speech,
                        )
                    }
                }
                _ => bound_as(&request, &backend, None)?,
            };
        let voice_id = self.assigned_voice(
            &file,
            &owner,
            &persona,
            &voice_id,
            catalogue,
            parent.filter(|_| role == "helper"),
        );
        // Its picture: the one it is given, else the one its persona has of its own.
        let given = creation_picture(&asked(&request.avatar_base64))?;
        let avatar = match &given {
            Some((_, digest)) => Some(digest.clone()),
            None => definition
                .as_ref()
                .and_then(|persona| persona["id"].as_str())
                .and_then(|id| self.book.picture_of(&owner, id)),
        };
        let record = AgentRecord {
            agent_id: ids::hex(8),
            session,
            persona,
            backend,
            cwd,
            model: request.model.unwrap_or_default().trim().to_string(),
            effort,
            mcp_servers: request.mcp_servers,
            codex_home,
            codex_provider,
            agy_home,
            agy_provider,
            cloud_speech,
            is_test: request.test.unwrap_or_default(),
            conversation_id: forked.unwrap_or_else(ids::uuid),
            created_at_ms: self.now_ms(),
            parent_agent_id: parent.map(|parent| parent.agent_id.clone()),
            parent_turn_id,
            role: if role == "helper" {
                role.to_string()
            } else {
                String::new()
            },
            helper_state: helpers::initial_state(role).map(str::to_string),
            voice_id,
            personality,
            avatar_symbol,
            avatar,
            ..AgentRecord::default()
        };
        // Refused before anything is written: an agent whose backend this Host lacks.
        let setup = setup(&self.works, &self.delegation_desk, &self.versions, &record)?;
        // Its picture is kept before the agent that names it.
        if let Some((bytes, digest)) = &given {
            let kept = self.works.blobs.put(&picture_name(digest), bytes);
            kept.map_err(|error| error.to_string())?;
        }
        self.put_launch(&record)?;
        self.members.push(Arc::new(Member {
            record: record.clone(),
            agent: agent::spawn(setup),
        }));
        self.publish();
        // The apps are told when the fleet has the agent: that it is there, and then what
        // an agent that has never run is doing, in the Python Host's order. That its
        // conversation changed is not said: nothing is in it, and the Python Host says so
        // when the first thing is written to it, as the agent's own thread does here.
        let (hub, now, new) = (&self.works.hub, self.now_ms(), agent::never_ran());
        let made = if was_forked {
            wire::roster_forked(&record)
        } else {
            wire::roster_created(&record)
        };
        hub.publish(made, now);
        hub.publish(wire::state(&record, &new, &record.backend, None), now);
        hub.publish(wire::activity(&record, &new), now);
        Ok(record)
    }

    /// Makes a janitor as one. An id or a session name another member has is not given
    /// twice, and neither is a tool this Host has not.
    fn make_janitor(&mut self, seed: JanitorSeed) -> Result<AgentRecord, NotMade> {
        // One of the Host's own comes with its id, and is installed before anybody listens.
        // Any other is made because a request asked for it.
        let by_request = seed.agent_id.is_none();
        let agent_id = seed.agent_id.unwrap_or_else(|| ids::hex(8));
        let has_id = |member: &Arc<Member>| member.record.agent_id == agent_id;
        if seed.session.is_empty() || self.taken(&seed.session) || self.members.iter().any(has_id) {
            let why = "The janitor's identity is already owned";
            return Err(Told::new(409, "creation_conflict", why).into());
        }
        let default_cwd = &self.works.config.default_cwd;
        let cwd = crate::config::working_dir(&seed.cwd, &crate::config::home(), default_cwd);
        let record = AgentRecord {
            agent_id,
            session: seed.session,
            persona: seed.persona,
            backend: clarp_backend::canonical_id(&seed.backend).to_string(),
            cwd: cwd.display().to_string(),
            model: seed.model,
            effort: seed.effort,
            conversation_id: ids::uuid(),
            created_at_ms: self.now_ms(),
            is_janitor: true,
            role: JANITOR.to_string(),
            // No voice of its own, in the Python Host's two words for it: one for a janitor
            // the Host installs, one for a janitor a request makes.
            voice_id: if by_request { "" } else { "{}" }.to_string(),
            ..AgentRecord::default()
        };
        let setup = setup(&self.works, &self.delegation_desk, &self.versions, &record)?;
        if by_request {
            self.put_launch(&record)?;
        } else {
            self.put(&record)?;
        }
        self.members.push(Arc::new(Member {
            record: record.clone(),
            agent: agent::spawn(setup),
        }));
        self.publish();
        if by_request {
            // The apps are told that it is there as what it is so far, as the Python Host
            // tells them. That a chat is ready nobody is told: a janitor is not spoken to,
            // and the janitors' own word follows when it has its job.
            let (hub, now, new) = (&self.works.hub, self.now_ms(), agent::never_ran());
            hub.publish(wire::state(&record, &new, &record.backend, None), now);
            hub.publish(wire::activity(&record, &new), now);
        }
        Ok(record)
    }

    /// Lazily creates or synchronizes the anonymous internal Oracle primary agent.
    fn ensure_oracle_internal(
        &mut self,
        backend: String,
        model: String,
        effort: String,
    ) -> Result<Result<Amended, NotMade>, Unavailable> {
        let backend = clarp_backend::canonical_id(backend.trim()).to_string();
        if clarp_backend::by_id(&backend).is_none() {
            return Ok(Err(
                format!("this Host has no backend named `{backend}`").into()
            ));
        }
        let model = model.trim().to_string();
        let effort = roster::effort(&effort, clarp_backend::efforts(&backend)).unwrap_or_default();
        if let Some(at) = self.members.iter().position(|member| {
            member.record.is_oracle_internal
                || member.record.session == clarp_kernel::oracle::INTERNAL_PRIMARY_SESSION
        }) {
            let before = &self.members[at].record;
            let mut record = before.clone();
            record.backend = backend;
            record.model = model;
            record.effort = effort;
            record.is_oracle_internal = true;
            record.muted = true;
            record.heartbeat_enabled = false;
            record.is_janitor = false;
            record.archived_at_ms = None;
            record.archived_by = None;
            record.role = ORACLE_INTERNAL_ROLE.to_string();
            record.persona = "Oracle".to_string();
            if record.personality.is_empty() {
                record.personality = ORACLE_INTERNAL_PERSONALITY.to_string();
            }
            let (took, taken) = oneshot::channel();
            if record == *before {
                let _ = took.send(());
                return Ok(Ok(Amended { record, taken }));
            }
            self.replace(at, record.clone(), took)?;
            return Ok(Ok(Amended { record, taken }));
        }
        let record = AgentRecord {
            agent_id: ids::hex(8),
            session: clarp_kernel::oracle::INTERNAL_PRIMARY_SESSION.to_string(),
            persona: "Oracle".to_string(),
            backend,
            cwd: self.works.config.default_cwd.display().to_string(),
            model,
            effort,
            conversation_id: ids::uuid(),
            created_at_ms: self.now_ms(),
            muted: true,
            heartbeat_enabled: false,
            is_janitor: false,
            is_oracle_internal: true,
            role: ORACLE_INTERNAL_ROLE.to_string(),
            voice_id: "{}".to_string(),
            personality: ORACLE_INTERNAL_PERSONALITY.to_string(),
            ..AgentRecord::default()
        };
        let setup = match setup(&self.works, &self.delegation_desk, &self.versions, &record) {
            Ok(setup) => setup,
            Err(why) => return Ok(Err(why.into())),
        };
        if let Err(why) = self.put(&record) {
            return Ok(Err(why.into()));
        }
        self.members.push(Arc::new(Member {
            record: record.clone(),
            agent: agent::spawn(setup),
        }));
        self.publish();
        let (took, taken) = oneshot::channel();
        let _ = took.send(());
        Ok(Ok(Amended { record, taken }))
    }

    /// `of_any`: the change is the janitors' own, and may be of a janitor.
    fn amend(
        &mut self,
        key: &str,
        change: Amend,
        of_any: bool,
    ) -> Result<Result<Amended, NotAmended>, Unavailable> {
        let found = if of_any {
            self.place_of_any(key)
        } else {
            self.place_of(key)
        };
        let Some(at) = found else {
            return Ok(Err(NotAmended::Unknown));
        };
        self.members[at].agent.accepting_work()?;
        // A contact chosen by the rule is chosen here, in the turn that gives it.
        let change = match change {
            Amend::ContactAuto(fetched) => match self.contact_of_assignment(at, &fetched)? {
                Some(name) => Amend::Contact(name, fetched),
                None => return Ok(Err(NotAmended::NoContact)),
            },
            other => other,
        };
        let before = &self.members[at].record;
        let mut record = before.clone();
        let assigned = matches!(change, Amend::Contact(..) | Amend::ContactAuto(_));
        // Who puts it away or takes it back, as the Host's log names them.
        let archiver = match &change {
            Amend::Archive(_) => Some(ArchivedBy::host().said()),
            Amend::ArchiveBy(_, by) => Some(by.said()),
            _ => None,
        };
        let edits_mcp = matches!(change, Amend::McpServers(_));
        match change {
            Amend::Mute(muted) => record.muted = muted,
            Amend::Snooze(until) => record.snoozed_until = until,
            Amend::Heartbeat(on) => record.heartbeat_enabled = on,
            Amend::Rename(name) => {
                if let Some(owner) = self.owner_of_name(&name, &record.agent_id) {
                    return Ok(Err(NotAmended::Occupied {
                        owner: owner.persona.clone(),
                        session: owner.session.clone(),
                    }));
                }
                if record.persona != name {
                    let file = self.voice_pool_settings();
                    let [roster, _, _] = crate::owner::personas(&file);
                    let host = clarp_kernel::voice_profile::HostView {
                        voices: crate::owner::voices(&file),
                        ..Default::default()
                    };
                    let pool = clarp_kernel::voice_pool::Pool {
                        host: &host,
                        configured_cartesia: &[],
                        catalogue: &VoiceCatalogue::default(),
                        roster: &roster,
                    };
                    record.voice_id = pool.pinned_before_rename(&record.persona, &record.voice_id);
                }
                record.persona = name;
            }
            // Put away again, an agent is put away now.
            Amend::Archive(archived) => {
                record.archived_at_ms = archived.then(|| self.now_ms());
                record.archived_by = archived.then(ArchivedBy::host);
            }
            Amend::ArchiveBy(archived, by) => {
                record.archived_at_ms = archived.then(|| self.now_ms());
                record.archived_by = archived.then_some(by);
            }
            Amend::Tune { model, effort } => {
                if let Some(model) = model {
                    record.model = model;
                }
                if let Some(effort) = effort {
                    record.effort = effort;
                }
            }
            Amend::Tool(backend) => record.backend = clarp_backend::canonical_id(&backend).into(),
            Amend::RetiredAgy => {
                if record.backend == clarp_backend::LEGACY_AGY {
                    record.backend = clarp_backend::agy_acp::ID.to_string();
                }
            }
            Amend::ToolChanged {
                backend,
                model,
                effort,
            } => {
                record.backend = backend;
                record.model = model;
                record.effort = effort;
            }
            Amend::McpServers(names) => record.mcp_servers = Some(names),
            Amend::Provider {
                codex_home,
                codex_provider,
                agy_home,
                agy_provider,
                cloud_speech,
            } => {
                record.codex_home = codex_home;
                record.codex_provider = codex_provider;
                record.agy_home = agy_home;
                record.agy_provider = agy_provider;
                record.cloud_speech = cloud_speech;
            }
            Amend::Readers(readers) => record.readers = readers,
            Amend::Voice {
                provider,
                voice,
                target_id,
                by_agent,
            } => {
                if record.agent_id != target_id {
                    return Ok(Err(NotAmended::Unknown));
                }
                // The binding or reader grant may have changed since the route's check.
                if let Some(by) = by_agent.as_ref() {
                    let caller = self
                        .members
                        .iter()
                        .find(|member| member.record.agent_id == *by);
                    if !caller.is_some_and(|caller| {
                        crate::bound_privacy::may_read(
                            &crate::bound_privacy::Reader::agent(&caller.record),
                            &record,
                        )
                    }) {
                        return Ok(Err(NotAmended::Unknown));
                    }
                }
                let occupied = self
                    .members
                    .iter()
                    .filter(|other| {
                        other.record.agent_id != record.agent_id
                            && !other.record.is_janitor
                            && !other.record.is_oracle_internal
                    })
                    .find(|other| {
                        clarp_kernel::said::resolve_voice(Some(&other.record.voice_id), &provider)
                            .as_deref()
                            == Some(voice.as_str())
                    });
                if let Some(other) = occupied {
                    return Ok(Err(NotAmended::Occupied {
                        owner: other.record.persona.clone(),
                        session: other.record.session.clone(),
                    }));
                }
                record.voice_id =
                    clarp_kernel::said::merge_voice(Some(&record.voice_id), &provider, &voice);
            }

            Amend::Narration(level) => record.narration = level,
            // A janitor is that and nothing else: no helper of anybody, and not woken by
            // the heartbeat. Let go, it is an agent like any other again.
            Amend::Janitor(is) => {
                record.is_janitor = is;
                record.change_role(if is {
                    JANITOR.to_string()
                } else {
                    String::new()
                });
                record.heartbeat_enabled = record.heartbeat_enabled && !is;
            }
            Amend::Portraits { kept, worn } => {
                record.portraits = kept;
                if worn.is_some() {
                    record.avatar = worn;
                }
            }
            // Chosen above.
            Amend::ContactAuto(_) => {}
            Amend::ConversationId(conversation_id) => {
                record.conversation_id = conversation_id;
            }
            Amend::Contact(name, catalogue) => {
                if let Some(owner) = self.owner_of_name(&name, &record.agent_id) {
                    return Ok(Err(NotAmended::Occupied {
                        owner: owner.persona.clone(),
                        session: owner.session.clone(),
                    }));
                }
                let file = self.voice_pool_settings();
                let [named, cartesia, gemini] = crate::owner::personas(&file);
                let owner = Owner {
                    roster: &named,
                    cartesia: &cartesia,
                    gemini: &gemini,
                };
                let Some(persona) = self.book.named(&owner, &name) else {
                    return Ok(Err(NotAmended::Unknown));
                };
                let of_persona = |key: &str| persona[key].as_str().unwrap_or("").to_string();
                record.persona = of_persona("name");
                let voice = of_persona("voice_id");
                let voice = if voice.is_empty() { "{}" } else { &voice };
                record.voice_id =
                    self.assigned_voice(&file, &owner, &record.persona, voice, &catalogue, None);
                record.personality = of_persona("personality");
                record.avatar_symbol = of_persona("avatar_symbol");
                record.avatar = persona["id"]
                    .as_str()
                    .and_then(|id| self.book.picture_of(&owner, id));
            }
        }
        let (took, taken) = oneshot::channel();
        if record == *before {
            let _ = took.send(());
            return Ok(Ok(Amended { record, taken }));
        }
        let renamed = record.persona != before.persona && !assigned;
        let roster_kind = if record.muted != before.muted {
            Some("mute-changed")
        } else if record.snoozed_until != before.snoozed_until {
            Some("snooze-changed")
        } else if record.archived_at_ms.is_some() != before.archived_at_ms.is_some()
            || record.archived_by != before.archived_by
        {
            // Put away again by someone else: the apps are told who it is now.
            Some("archive-changed")
        } else {
            None
        };
        // An MCP edit to an archived agent changes only its tool selection.
        let put_away = record.archived_at_ms.is_some() && !edits_mcp;
        self.replace(at, record.clone(), took)?;
        if renamed {
            self.works.hub.publish(
                wire::roster_renamed(&record.session, &record.persona),
                self.now_ms(),
            );
        }
        // Each archive and restore is a line in the Host's log: what, which agent, and who.
        if let Some(archiver) = &archiver {
            eprintln!(
                "clarp-host: agent {}: {} ({}) by {archiver} at {}",
                if record.archived_at_ms.is_some() {
                    "archived"
                } else {
                    "restored"
                },
                record.session,
                record.agent_id,
                wire::iso(self.now_ms()),
            );
        }
        if roster_kind == Some("archive-changed") {
            self.works
                .hub
                .publish(wire::roster_archived(&record), self.now_ms());
        } else if roster_kind == Some("snooze-changed") {
            self.works
                .hub
                .publish(wire::roster_snoozed(&record), self.now_ms());
        } else if let Some(kind) = roster_kind {
            self.tell_roster(kind, &record.session);
        }
        if put_away {
            self.abandon_helpers_of(&record.agent_id)?;
        }
        Ok(Ok(Amended { record, taken }))
    }

    /// Where the agent a request names is in the list: by its session name, or by its id.
    /// A janitor is no agent a request means: what is done to an agent of the roster is
    /// not done to one ([`Self::place_of_any`] is for who means either).
    fn place_of(&self, key: &str) -> Option<usize> {
        self.place_of_any(key).filter(|at| {
            let record = &self.members[*at].record;
            !record.is_janitor && !record.is_oracle_internal
        })
    }

    /// Where a member of the fleet is in the list, an agent of the roster or a janitor.
    fn place_of_any(&self, key: &str) -> Option<usize> {
        if key.is_empty() {
            return None;
        }
        let by = |find: &dyn Fn(&AgentRecord) -> bool| {
            self.members.iter().position(|member| find(&member.record))
        };
        by(&|record| record.session == key).or_else(|| by(&|record| record.agent_id == key))
    }

    /// Keeps an agent as a change left it, and tells its own thread and everyone who reads
    /// the fleet. `took` is done when the agent's thread has the change.
    fn replace(
        &mut self,
        at: usize,
        record: AgentRecord,
        took: oneshot::Sender<()>,
    ) -> Result<(), Unavailable> {
        if record.archived_at_ms.is_some() && self.members[at].record.archived_at_ms.is_none() {
            self.stop_for_roster(&record, "agent archived", None)?;
        } else {
            self.put(&record).map_err(Unavailable::new)?;
        }
        self.replaced(at, record, took);
        Ok(())
    }

    fn replaced(&mut self, at: usize, record: AgentRecord, took: oneshot::Sender<()>) {
        // The agent's thread is told in the order the fleet made the changes.
        let agent = self.members[at].agent.clone();
        agent.amended(record.clone(), took);
        self.members[at] = Arc::new(Member { record, agent });
        self.publish();
    }

    /// Moves a helper where an event takes it ([`helpers::next_state`]). Answers the state
    /// it then has, or nothing when the event changes nothing for it. `announce` tells
    /// the apps to read the list again.
    fn helper_event(
        &mut self,
        agent_id: &str,
        event: &str,
        announce: bool,
    ) -> Result<Option<String>, Unavailable> {
        let Some(at) = self
            .members
            .iter()
            .position(|member| member.record.agent_id == agent_id)
        else {
            return Ok(None);
        };
        // A helper awaiting removal keeps its own tombstone, including when its parent goes.
        if self.members[at].agent.accepting_work().is_err() {
            return Ok(None);
        }
        let before = &self.members[at].record;
        let current = before.helper_state.as_deref().unwrap_or("");
        let Some(moved) = helpers::next_state(current, event) else {
            return Ok(None);
        };
        let view = self.members[at].agent.view();
        let last = view.status.last.as_ref();
        if event == "ended_unreported"
            && (!self.doing(&self.members[at]).idle()
                || last.is_none_or(|turn| {
                    turn.started_at_ms.is_none()
                        || turn.id.0 <= before.helper_accounted_turn.unwrap_or(0)
                }))
        {
            return Ok(None);
        }
        let mut record = before.clone();
        record.helper_state = Some(moved.state.to_string());
        record.helper_completed_at_ms = moved.completed.then(|| self.now_ms());
        let accounted = match event {
            "reported" => view
                .status
                .live
                .as_ref()
                .map(|live| live.turn.0)
                .or_else(|| last.map(|turn| turn.id.0)),
            "ended_unreported" | "marked_running" => last.map(|turn| turn.id.0),
            _ => None,
        };
        record.helper_accounted_turn = record.helper_accounted_turn.max(accounted);
        let before_dir = announce.then(|| self.directory.borrow().clone());
        let session = record.session.clone();
        // Nobody waits for the helper's own thread to have it.
        let (took, _taken) = oneshot::channel();
        self.replace(at, record, took)?;
        if let Some(before_dir) = before_dir {
            self.announce_helper_state(&before_dir, &session);
        }
        Ok(Some(moved.state.to_string()))
    }

    /// Explicit `/stop` on a helper: when it has no live turn, unpaused queue, active
    /// background job, or running child left, move `running` -> `ended-unreported` right away.
    fn helper_stopped(&mut self, agent_id: &str) -> Result<Option<String>, Unavailable> {
        let Some(at) = self
            .members
            .iter()
            .position(|member| member.record.agent_id == agent_id)
        else {
            return Ok(None);
        };
        if self.members[at].agent.accepting_work().is_err() {
            return Ok(None);
        }
        let before = &self.members[at].record;
        if before.helper_state.as_deref() != Some("running") {
            return Ok(None);
        }
        if !self.doing(&self.members[at]).idle() {
            return Ok(None);
        }
        let view = self.members[at].agent.view();
        let last = view.status.last.as_ref();
        let mut record = before.clone();
        record.helper_state = Some("ended-unreported".to_string());
        record.helper_completed_at_ms = None;
        record.helper_accounted_turn = record.helper_accounted_turn.max(last.map(|turn| turn.id.0));
        let before_dir = self.directory.borrow().clone();
        let session = record.session.clone();
        let (took, _taken) = oneshot::channel();
        self.replace(at, record, took)?;
        self.announce_helper_state(&before_dir, &session);
        Ok(Some("ended-unreported".to_string()))
    }

    /// Announces `helper-state` for `changed_session` and any ancestor helper whose derived
    /// `AboveWork::helper_state` changed as a result.
    fn announce_helper_state(&self, before_dir: &Directory, changed_session: &str) {
        self.tell_roster("helper-state", changed_session);
        let before_above = AboveWork::of(before_dir);
        let after_dir = self.directory.borrow().clone();
        let after_above = AboveWork::of(&after_dir);
        for member in &after_dir.members {
            if member.record.session == changed_session {
                continue;
            }
            let prev = before_dir
                .named(&member.record.agent_id)
                .and_then(|old| before_above.helper_state(old));
            let next = after_above.helper_state(member);
            if prev != next {
                self.tell_roster("helper-state", &member.record.session);
            }
        }
    }

    /// The helpers an agent made that are not finished lose it: it was removed or put
    /// away. Nothing else follows from that; a helper is never removed with its maker.
    fn abandon_helpers_of(&mut self, agent_id: &str) -> Result<(), Unavailable> {
        let children: Vec<String> = self
            .members
            .iter()
            .filter(|member| member.record.parent_agent_id.as_deref() == Some(agent_id))
            .map(|member| member.record.agent_id.clone())
            .collect();
        for child in children {
            self.helper_event(&child, "parent_gone", false)?;
        }
        Ok(())
    }

    fn noted(&mut self, sender: &str, target: &str) -> Result<(), Unavailable> {
        if sender.is_empty() || target.is_empty() || sender == target {
            return Ok(());
        }
        let parent_of = |agent_id: &str| {
            self.members
                .iter()
                .find(|member| member.record.agent_id == agent_id)
                .and_then(|member| member.record.parent_agent_id.clone())
        };
        let (senders, targets) = (parent_of(sender), parent_of(target));
        if senders.as_deref() == Some(target) {
            self.helper_event(sender, "reported", true)?;
            self.helper_reported(sender, target);
        } else if targets.as_deref() == Some(sender) {
            self.helper_event(target, "parent_prompted", true)?;
        }
        Ok(())
    }

    /// A helper reported to the agent that made it: the owner is told where they want it
    /// (event `helper_report`, off unless they chose it). The report itself is a message in
    /// the maker's chat, whose reply tells the owner as any reply does: this is only that it
    /// came. Nothing is published when the owner does not want it, so an app that does not
    /// know the event shows nothing of it.
    fn helper_reported(&self, helper_id: &str, maker_id: &str) {
        use clarp_kernel::notify_events::{Event, KEY, Loc, Settings};
        let find = |id: &str| {
            self.members
                .iter()
                .find(|member| member.record.agent_id == id)
                .map(|member| &member.record)
        };
        let (Some(helper), Some(maker)) = (find(helper_id), find(maker_id)) else {
            return;
        };
        let settings = Settings::stored(self.settings.get(KEY).map(String::as_str));
        let muted = maker.muted || maker.is_helper() || maker.is_quiet();
        if !settings.alerts(Event::HelperReport, &maker.agent_id, muted, true) {
            return;
        }
        let now = self.now_ms();
        let body = Loc::new(
            "notify.body.helper_reported",
            &[crate::pusher::display_name(helper)],
        );
        let notification_id = format!("helper-{}-{now}", helper.agent_id);
        let order = crate::pusher::Order::observe(self.works.clock.as_ref());
        let mut told = serde_json::json!({
            "type": "user-notification",
            "event": Event::HelperReport.id(),
            "notification_id": notification_id,
            "agent_id": maker.agent_id,
            "session": maker.session,
            "persona": maker.persona,
            "origin": "agent",
            "reason": "helper_report",
            "helper_agent_id": helper.agent_id,
            "helper_session": helper.session,
            "cause_message_id": "",
            "source_message_id": "",
            "preview": body.english(),
            "body_loc_key": body.key,
            "body_loc_args": body.args,
            "done_ts": now,
            "badge": false,
            "unread": false,
            "push": true,
            "alert": true,
            "muted": false,
        });
        order.event(&mut told);
        self.works.hub.publish(told, now);
        let mut extra = serde_json::Map::new();
        extra.insert("helper_agent_id".into(), serde_json::json!(helper.agent_id));
        extra.insert("helper_session".into(), serde_json::json!(helper.session));
        self.works.pusher.turn_done(crate::pusher::TurnDone {
            order,
            session: maker.session.clone(),
            persona: maker.persona.clone(),
            notification_id,
            preview: body.english(),
            event: Event::HelperReport,
            agent_id: maker.agent_id.clone(),
            body_loc: Some(body),
            extra,
            ..crate::pusher::TurnDone::default()
        });
    }

    fn mark(
        &mut self,
        key: &str,
        state: &str,
        by: &str,
    ) -> Result<Result<String, Told>, Unavailable> {
        let Some(event) = helpers::marked(state) else {
            let why = "state must be done, failed or running";
            return Ok(Err(Told::new(400, "invalid_state", why)));
        };
        let no_agent =
            |named: &str| Told::new(404, "agent_not_found", format!("No live agent: {named}"));
        let Some(at) = self.place_of(key) else {
            return Ok(Err(no_agent(key)));
        };
        self.members[at].agent.accepting_work()?;
        let helper = self.members[at].record.clone();
        if !helper.is_helper() {
            let why = format!("{} is not a helper", helper.session);
            return Ok(Err(Told::new(409, "not_a_helper", why)));
        }
        if !by.is_empty() {
            let Some(marker) = self.place_of(by) else {
                return Ok(Err(no_agent(by)));
            };
            if Some(&self.members[marker].record.agent_id) != helper.parent_agent_id.as_ref() {
                let why = "Only the helper's parent or the user may mark it";
                return Ok(Err(Told::new(403, "not_parent", why)));
            }
        }
        if helper.helper_state.as_deref() == Some(state) {
            return Ok(Ok(state.to_string()));
        }
        match self.helper_event(&helper.agent_id, event, true)? {
            Some(new) => Ok(Ok(new)),
            None => {
                let now = helper.helper_state.as_deref().unwrap_or("None");
                let why = format!("{} is {now}; cannot mark {state}", helper.session);
                Ok(Err(Told::new(409, "illegal_transition", why)))
            }
        }
    }

    /// What an agent is doing right now, as the list of agents counts it.
    fn doing(&self, member: &Member) -> helpers::Doing {
        doing(&self.members, member)
    }
}

/// What an agent is doing right now, among the agents of the roster: whether a turn runs or
/// waits, the background processes it left running, its helpers at work, and when anything
/// of it last changed.
pub fn doing(members: &[Arc<Member>], member: &Member) -> helpers::Doing {
    {
        let view = member.agent.view();
        let children: Vec<&Member> = members
            .iter()
            .map(|child| &**child)
            .filter(|child| child.record.parent_agent_id.as_ref() == Some(&member.record.agent_id))
            .collect();
        let helper_sessions: Vec<&str> = children
            .iter()
            .filter(|child| child.record.is_helper())
            .map(|child| child.record.session.as_str())
            .collect();
        let processes = view
            .jobs
            .iter()
            .filter(|job| job.status.is_active())
            .filter(|job| {
                !view.mirrored_provider(&job.id)
                    && wire::mirrored_helper(job, &helper_sessions).is_none()
            });
        let last_job = view.jobs.iter().map(|job| job.updated_at_ms).max();
        let last_turn = view.status.last.as_ref().map(|last| last.ended_at_ms);
        helpers::Doing {
            // A paused queue will not run on its own, so paused queued turns must not keep a
            // stopped helper stuck in `running` forever.
            busy: view.status.live.is_some()
                || (!view.status.paused && !view.status.waiting.is_empty()),
            active_jobs: processes.count(),
            // A helper that reported and is still in its turn works for it all the same.
            running_children: children
                .iter()
                .filter(|child| child.shown_helper_state() == Some("running"))
                .count(),
            idle_since_ms: [Some(member.record.created_at_ms), last_job, last_turn]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(0),
        }
    }
}

impl Fleet {
    /// Now and then: a helper that is working and has sat idle too long counts as having
    /// reported, and a helper that has been done for long enough is put away.
    fn look_after_helpers(&mut self) -> Result<(), Unavailable> {
        let now = self.now_ms();
        let idle_after = self.works.config.helper_idle_after_ms;
        let quiet: Vec<_> = self
            .members
            .iter()
            .filter(|member| member.record.helper_state.as_deref() == Some("running"))
            .filter_map(|member| {
                let doing = self.doing(member);
                let view = member.agent.view();
                let ended = doing.idle()
                    && view.status.last.as_ref().is_some_and(|last| {
                        last.started_at_ms.is_some()
                            && last.id.0 > member.record.helper_accounted_turn.unwrap_or(0)
                    });
                let event = if ended {
                    "ended_unreported"
                } else if helpers::idle_due(Some("running"), &doing, now, idle_after) {
                    "went_idle"
                } else {
                    return None;
                };
                Some((member.record.agent_id.clone(), event))
            })
            .collect();
        for (agent_id, event) in quiet {
            self.helper_event(&agent_id, event, true)?;
        }
        let kept: Vec<helpers::Kept<'_>> = self
            .members
            .iter()
            .map(|member| helpers::Kept {
                agent_id: &member.record.agent_id,
                role: member.record.role(),
                helper_state: member.record.helper_state.as_deref().unwrap_or(""),
                archived: member.record.archived_at_ms.is_some(),
                helper_completed_at: member.record.helper_completed_at_ms,
            })
            .collect();
        let grace = self.works.config.helper_archive_grace_ms;
        let done: Vec<String> = helpers::archive_due(&kept, now, grace)
            .into_iter()
            .map(str::to_string)
            .collect();
        for agent_id in done {
            if let Ok(Ok(amended)) = self.amend(&agent_id, Amend::Archive(true), false) {
                self.tell_roster("helper-state", &amended.record.session);
            }
        }
        Ok(())
    }

    fn adopt(&mut self, mut record: AgentRecord) -> Result<Adopted, String> {
        if record.agent_id.trim().is_empty() || record.session.trim().is_empty() {
            return Err("an agent that arrives needs its id and its session name".to_string());
        }
        if self
            .members
            .iter()
            .any(|member| member.record.agent_id == record.agent_id)
        {
            return Err(format!(
                "this Host already has the agent {}",
                record.agent_id
            ));
        }
        if self.taken(&record.session) {
            return Err(format!(
                "this Host already has an agent called {}",
                record.session
            ));
        }
        if record.conversation_id.trim().is_empty() {
            record.conversation_id = ids::uuid();
        }
        record.deleted_at_ms = None;
        let setup = setup(&self.works, &self.delegation_desk, &self.versions, &record)?;
        let cwd = Path::new(&record.cwd);
        let cwd_created = match std::fs::metadata(cwd) {
            Ok(metadata) if metadata.is_dir() => false,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound && cwd.is_absolute() => {
                std::fs::create_dir_all(cwd).map_err(|why| {
                    format!("cannot create working directory {}: {why}", cwd.display())
                })?;
                true
            }
            _ => return Err(format!("{} is not a directory on this machine", record.cwd)),
        };
        self.put(&record)?;
        self.gone.remove(&record.agent_id);
        let member = Arc::new(Member {
            record: record.clone(),
            agent: if record.archived_at_ms.is_some() {
                agent::dormant(setup)
            } else {
                agent::spawn(setup)
            },
        });
        self.members.push(member.clone());
        self.publish();
        self.works
            .hub
            .publish(wire::roster_created(&record), self.now_ms());
        Ok(Adopted {
            member,
            cwd_created,
        })
    }

    fn remember_owner(&mut self, record: &AgentRecord) {
        self.delegation_desk.known_record(record);
        if record.is_oracle_internal {
            return;
        }
        if !self
            .cwd_owners
            .get(&record.agent_id)
            .is_some_and(|(cwd, janitor)| cwd == &record.cwd && *janitor == record.is_janitor)
        {
            Arc::make_mut(&mut self.cwd_owners).insert(
                record.agent_id.clone(),
                (record.cwd.clone(), record.is_janitor),
            );
        }
    }

    /// The fleet is the single writer. A failed registration cannot count a launch.
    fn put_launch(&mut self, record: &AgentRecord) -> Result<(), String> {
        let Some(usage) = launches::launched(&self.launch_usage, &record.cwd, self.now_ms()) else {
            return self.put(record);
        };
        let bytes = serde_json::to_vec(&usage).map_err(|e| e.to_string())?;
        let agent = serde_json::to_vec(record).map_err(|e| e.to_string())?;
        self.store
            .put_together(&[
                (AGENTS.into(), record.agent_id.clone(), Some(agent)),
                (shelf(LAUNCH_USAGE), usage.path.clone(), Some(bytes)),
            ])
            .map_err(|e| e.to_string())?;
        Arc::make_mut(&mut self.launch_usage).insert(usage.path.clone(), usage);
        self.remember_owner(record);
        Ok(())
    }

    fn put(&mut self, record: &AgentRecord) -> Result<(), String> {
        let stored = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        self.store
            .put(AGENTS, &record.agent_id, &stored)
            .map_err(|error| error.to_string())?;
        self.remember_owner(record);
        Ok(())
    }

    fn stored_agent(&self, id: &str) -> Result<Option<AgentRecord>, Unavailable> {
        self.store
            .get(AGENTS, id)
            .map_err(|e| Unavailable::new(e.to_string()))?
            .map(|b| serde_json::from_slice(&b).map_err(|e| Unavailable::new(e.to_string())))
            .transpose()
    }
    fn past_ledger(
        &self,
        plan: &str,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        let Some(record) = self
            .stored_agent(crate::goaltool::owner_of(plan))?
            .filter(|r| r.deleted_at_ms.is_some())
        else {
            return Ok((vec![], false));
        };
        if !record.ledger_retired {
            return Err(Unavailable::new(
                "goal ledger retirement is incomplete".into(),
            ));
        }
        let log = self
            .works
            .engine
            .open(
                &self
                    .works
                    .config
                    .data_dir
                    .join("agents")
                    .join(record.agent_id),
                self.works.codecs.clone(),
            )
            .map_err(|e| Unavailable::new(e.to_string()))?;
        clarp_actor::read_goal_events(log.as_ref(), plan, after, limit)
            .map_err(|e| Unavailable::new(e.to_string()))
    }

    fn remove(&mut self, session: &str) -> Result<bool, Unavailable> {
        let of_the_roster =
            |member: &Arc<Member>| member.record.session == session && !member.record.is_janitor;
        let Some(at) = self.members.iter().position(of_the_roster) else {
            return Ok(false);
        };
        let mut record = self.members[at].record.clone();
        // An agent asked to close before is not stopped twice: it was deleted then.
        let asked_before = self.closing.get(&record.agent_id).copied();
        record.deleted_at_ms = Some(asked_before.unwrap_or_else(|| self.now_ms()));
        let agent = self.members[at].agent.clone();
        if asked_before.is_none() {
            self.stop_for_roster(&record, "agent deleted", Some(&agent))?;
            self.closing.insert(
                record.agent_id.clone(),
                record.deleted_at_ms.unwrap_or_default(),
            );
        }
        // Its thread is the one writer of what is its own: until it has closed, nothing of
        // that is touched, and the agent stays as it is. Its tombstone is kept.
        if !agent.close(agent::CLOSE_WITHIN) {
            return Err(Unavailable::new(format!(
                "The agent's thread did not answer within {} seconds, so it is not removed yet: ask again to finish removing it.",
                agent::CLOSE_WITHIN.as_secs()
            )));
        }
        self.closing.remove(&record.agent_id);
        self.gone.insert(
            record.agent_id.clone(),
            (record.persona.clone(), record.session.clone()),
        );
        self.members.remove(at);
        let retired = retire_goals(
            &self.works,
            &record,
            record.deleted_at_ms.unwrap_or_default(),
        );
        self.abandon_helpers_of(&record.agent_id)?;
        if self.focus.as_deref() == Some(record.agent_id.as_str()) {
            self.focus = None;
            // A focus that names no agent is left out when the Host starts again.
            if let Err(why) = self.store.delete(SETTINGS, FOCUS) {
                self.works.log.unkept("focus", &why.to_string());
            }
        }
        self.publish();
        self.tell_roster("deleted", session);
        // And that it stopped, because it was removed.
        let now = self.now_ms();
        for told in wire::removed(&record, now) {
            self.works.hub.publish(told, now);
        }
        if let Err(why) = retired.and_then(|()| {
            record.ledger_retired = true;
            self.put(&record)
        }) {
            // Removal was already published. The durable tombstone keeps past
            // pages closed until startup finishes the retirement.
            self.works.log.unkept("goal ledger retirement", &why);
        }
        Ok(true)
    }

    fn select(
        &mut self,
        session: &str,
        announce: bool,
    ) -> Result<Option<AgentRecord>, Unavailable> {
        let Some(record) = self
            .members
            .iter()
            .find(|member| member.record.session == session && !member.record.is_janitor)
            .map(|member| member.record.clone())
        else {
            return Ok(None);
        };
        let already = self.focus.as_deref() == Some(record.agent_id.as_str());
        if !already {
            self.store
                .put(SETTINGS, FOCUS, record.agent_id.as_bytes())
                .map_err(|error| Unavailable::new(error.to_string()))?;
            self.focus = Some(record.agent_id.clone());
            self.publish();
        }
        if announce {
            let now = self.now_ms();
            let order = crate::pusher::Order::observe(self.works.clock.as_ref());
            let mut focus = wire::focus(&record);
            order.boundary(&mut focus);
            self.works.hub.publish(focus, now);
            // The chat is open on a device: the phones take its notifications down.
            self.works.pusher.read(crate::pusher::Read {
                order,
                session: record.session.clone(),
                decision_id: String::new(),
            });
        }
        Ok(Some(record))
    }

    fn issue(
        &mut self,
        device_name: &str,
        scope: Scope,
        ttl_seconds: i64,
    ) -> Result<Issued, String> {
        let now = self.now_ms();
        let (issued, pending) = pairing::issue(device_name, scope, ttl_seconds, now)?;
        // Codes that ran out are swept when the next one is made.
        for (digest, stored) in self.store.list(CODES).map_err(|error| error.to_string())? {
            let expired = serde_json::from_slice::<PendingCode>(&stored)
                .map_or(true, |code| code.expires_at < now);
            if expired {
                // One that stays is swept again when the next code is made.
                if let Err(why) = self.store.delete(CODES, &digest) {
                    self.works.log.unkept("pairing code", &why.to_string());
                }
            }
        }
        let stored = serde_json::to_vec(&pending).map_err(|error| error.to_string())?;
        self.store
            .put(CODES, &pairing::digest(&issued.code), &stored)
            .map_err(|error| error.to_string())?;
        Ok(issued)
    }

    fn exchange(&mut self, code: &str, device_name: &str) -> Result<Paired, String> {
        let code = code.trim();
        if !pairing::looks_like_a_code(code) {
            return Err("invalid pairing code".to_string());
        }
        let digest = pairing::digest(code);
        let pending = self
            .store
            .get(CODES, &digest)
            .map_err(|error| error.to_string())?
            .and_then(|stored| serde_json::from_slice::<PendingCode>(&stored).ok())
            .ok_or("pairing code is invalid or already used")?;
        let (paired, device) = pairing::redeem(&pending, device_name, self.now_ms())?;
        let stored = serde_json::to_vec(&device).map_err(|error| error.to_string())?;
        // The device first, then the code is gone: a crash between the two leaves a device
        // nobody has the token of, never a code that works twice.
        self.store
            .put(DEVICES, &device.device_id, &stored)
            .map_err(|error| error.to_string())?;
        self.store
            .delete(CODES, &digest)
            .map_err(|error| error.to_string())?;
        self.devices
            .insert(device.token_hash.clone(), Arc::new(device));
        self.publish();
        Ok(paired)
    }

    fn revoke(&mut self, device_id: &str) -> Result<bool, Unavailable> {
        let Some(device) = self
            .devices
            .values()
            .find(|device| device.device_id == device_id)
            .cloned()
        else {
            return Ok(false);
        };
        let mut revoked = (*device).clone();
        revoked.revoked_at = Some(self.now_ms());
        let stored =
            serde_json::to_vec(&revoked).map_err(|error| Unavailable::new(error.to_string()))?;
        self.store
            .put(DEVICES, device_id, &stored)
            .map_err(|error| Unavailable::new(error.to_string()))?;
        self.devices.remove(&device.token_hash);
        self.publish();
        // Its push tokens stop at once: a revoked phone is not shown what agents say. The rows
        // keep their owner, and come back only when a paired device registers the token again.
        if let Ok(stopped) = self.push.disable("", device_id, None, self.now_ms()) {
            self.keep_push(&stopped)?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod opening_reads {
    use super::*;
    use clarp_ports::kv::{StoreError, Write};
    use std::cell::Cell;

    struct Observed {
        reads: Cell<usize>,
        scans: Cell<usize>,
    }
    impl KeyValue for Observed {
        fn get(&self, table: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
            self.reads.set(self.reads.get() + 1);
            assert_eq!(table, "kept.opening_by_turn");
            Ok((key == "agent:4").then(|| vec![4]))
        }
        fn list(&self, _: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
            self.scans.set(self.scans.get() + 1);
            Ok(vec![("previous".into(), vec![1])])
        }
        fn put(&mut self, _: &str, _: &str, _: &[u8]) -> Result<(), StoreError> {
            unreachable!()
        }
        fn put_together(&mut self, _: &[Write]) -> Result<(), StoreError> {
            unreachable!()
        }
        fn delete(&mut self, _: &str, _: &str) -> Result<bool, StoreError> {
            unreachable!()
        }
    }

    #[test]
    fn ordinary_audio_reads_at_most_one_key_and_walks_no_openings() {
        let port = Observed {
            reads: Cell::new(0),
            scans: Cell::new(0),
        };
        for (agent, turn, expected, reads) in [
            ("agent", 0, None, 0),
            ("agent", 3, None, 1),
            ("other", 4, None, 1),
            ("agent", 4, Some(vec![4]), 1),
        ] {
            port.reads.set(0);
            assert_eq!(read_opening_audio(&port, agent, turn).ok(), Some(expected));
            assert_eq!((port.reads.get(), port.scans.get()), (reads, 0));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod closing_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod retirement_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tolerance_tests;
