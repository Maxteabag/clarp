//! Core fleet data records, mutation requests, refusal types, and own-provider binding checks.

use std::collections::HashSet;
use std::sync::Arc;

use clarp_kernel::helpers;
use clarp_kernel::kept_portraits::Portrait;
use clarp_kernel::personas;
use clarp_kernel::voice_names::Snapshot as VoiceCatalogue;
use clarp_protocol::requests::CreateAgentRequest;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::agent::AgentHandle;

use super::Directory;

pub(crate) enum VoiceMigration {
    Plan,
    Reviewed(String),
    AtStart,
}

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
pub(super) struct Amended {
    pub(super) record: AgentRecord,
    pub(super) taken: oneshot::Receiver<()>,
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

pub(super) fn voice_or_contact(requested: String, contact: Option<&serde_json::Value>) -> String {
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

pub(super) fn creation_picture(base64: &str) -> Result<Option<(Vec<u8>, String)>, NotMade> {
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

pub(crate) enum PersonaRemoval {
    Removed,
    Missing,
    InUse,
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
pub(super) fn bound_as(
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
