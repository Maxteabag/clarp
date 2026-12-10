use super::*;

pub const QUIET_AFTER_MS: i64 = 1500;
/// How long the user must have been silent before a result, or what waits for them, is told.
pub const RESULT_SILENCE_MS: i64 = 4500;
/// A part the voice never began to speak stops holding back newer results after this long.
pub const RELAY_STALL_MS: i64 = 15_000;
/// A cue waits until the voice has been silent this long.
pub const CUE_QUIET_MS: i64 = 600;
/// How often it is looked what waits for the user, and how long after one thing was told
/// nothing else is.
pub const ATTENTION_EVERY_MS: i64 = 1000;
pub const ATTENTION_APART_MS: i64 = 4000;
/// A call that begins within this long of the one before goes on as that call.
pub const RESUME_WITHIN_MS: i64 = 30_000;
/// Silence of the voice is forwarded for this long after sound of it.
pub const HANGOVER_MS: i64 = 1200;
/// How long the user must have stopped talking before what they asked is routed.
pub const ROUTE_QUIET_MS: i64 = 1000;
/// A result is not told so soon after the voice spoke, or after the Host told it something.
pub(in crate::oracle) const AFTER_OUTPUT_MS: i64 = 800;
pub(in crate::oracle) const AFTER_APPEND_MS: i64 = 4000;
/// Words that follow within this long are one fragment, and how long one may grow.
pub(in crate::oracle) const FRAGMENT_GAP_MS: i64 = 1100;
pub(in crate::oracle) const FRAGMENT_SIGNS: usize = 32_000;
/// How many fragments of the talk are kept, and of how many relays where they stopped.
pub(in crate::oracle) const FRAGMENTS_KEPT: usize = 30;
pub(in crate::oracle) const CURSORS_KEPT: usize = 50;
/// How many of the contact's answers are kept as told under a delegation, the newest: so
/// that the same answer under another delegation in a later call is not told twice, while
/// what a thread keeps stays bounded.
pub(in crate::oracle) const FINDINGS_KEPT: usize = 500;
/// How loud sound must be to count as somebody speaking: the mean of its samples' squares.
pub(in crate::oracle) const AUDIBLE: f64 = 10_000.0;
/// Before anything happened.
pub(in crate::oracle) const NEVER: i64 = i64::MIN / 4;

pub(in crate::oracle) const STOP_SPEAKING: &str = "Stop speaking now and listen. Do not cancel agent work.";
pub(in crate::oracle) const NOTHING_KEPT: &str = "There is no stored agent reply to read in this call yet.";
pub(in crate::oracle) const UNSUPPORTED: &str = "Unsupported Oracle v2 command";
pub(in crate::oracle) const ROUTE_FAILED: &str =
    "Oracle v2 could not complete a backend request. Please try again.";

/// The moment something happens: on the clock a call is timed by, and on the wall's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    pub ms: i64,
    pub wall_ms: i64,
}

/// Provider actions that cross the conversation boundary in order with ordinary frames.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Hook {
    LocalInterrupt,
    DelegationRouting(String),
    DelegationFinished(String),
}

/// What a conversation tells the two sides of its call.
pub trait Wire {
    fn hook(&mut self, hook: Hook);
    fn voice(&mut self, said: Value);
    fn phone(&mut self, said: Value);
}

/// How what the user asks becomes work: a router decides, or everything goes to the contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Operator,
    DirectContact,
}

impl Strategy {
    /// The strategy of this name; a call that names none has the router decide.
    pub fn named(name: Option<&str>) -> Option<Self> {
        match name {
            None | Some("operator") => Some(Self::Operator),
            Some("direct_contact") => Some(Self::DirectContact),
            Some(_) => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::DirectContact => "direct_contact",
        }
    }
}

/// A piece of the talk: what one side said until the other spoke or a pause was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fragment {
    /// `user` or `assistant`.
    pub role: String,
    #[serde(default)]
    pub text: String,
    /// The connection it was said on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session: Option<String>,
    #[serde(default)]
    pub end_ms: i64,
    /// The number the talk had when it last grew; none on what was kept long ago.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
}

impl Fragment {
    pub(in crate::oracle) fn of_user(&self) -> bool {
        self.role == "user"
    }

    pub(in crate::oracle) fn says_something(&self) -> bool {
        !python::strip(&self.text).is_empty()
    }
}

/// The names the Host makes for what it tells the voice: each once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ids {
    stem: String,
    made: u64,
}

impl Ids {
    /// Names that begin with this, numbered from one.
    pub fn new(stem: &str) -> Self {
        Self {
            stem: stem.to_string(),
            made: 0,
        }
    }

    pub(in crate::oracle) fn next(&mut self) -> String {
        self.made += 1;
        format!("{}{}", self.stem, self.made)
    }
}

/// The thread a call belongs to: what was kept of it.
#[derive(Debug, Clone, Copy)]
pub struct Thread<'a> {
    pub thread_id: &'a str,
    /// What was kept of the talk when it last stopped; null on a new thread.
    pub saved: &'a Value,
    /// The delegations of this thread.
    pub work: &'a [String],
    /// What the user added to the thread for the voice to know.
    pub contexts: &'a [Value],
    /// What waits for the user that an earlier call of this thread told its voice of, each
    /// as its kind, a colon and its id.
    pub told: &'a [String],
}

/// What a call begins with.
#[derive(Debug, Clone)]
pub struct Begin<'a> {
    /// The connection of this call.
    pub provider_session: &'a str,
    /// Whose call it is.
    pub principal: &'a str,
    pub strategy: Strategy,
    /// The Oracle's contact, where one is chosen.
    pub contact: &'a str,
    /// What the ids of a call's own requests to its contact begin with.
    pub direct_prefix: &'a str,
    /// The thread the call belongs to.
    pub thread: Thread<'a>,
    pub ids: Ids,
}

/// What became of what a phone sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phoned {
    /// Nothing the Host takes: the phone was told.
    Unsupported,
    Taken,
    /// The phone ends the call; after it was put through to an agent, it names that handoff.
    Close {
        handoff_id: Option<String>,
    },
}

/// What waits for the user, as the Host has it.
#[derive(Debug, Clone, Copy)]
pub struct Waiting<'a> {
    pub decisions: &'a [Value],
    pub completions: &'a [Value],
}

/// The voice was told of something that waits for the user: to be kept, so that no later
/// call of the thread tells it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub kind: &'static str,
    pub id: String,
    pub reference_ts: i64,
}

/// An action of the router's that was begun for the words of the user: to be written, so
/// that it is not begun again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub revision: i64,
    pub index: usize,
    pub call_id: String,
    pub tool: String,
    /// What the tool is handed, in the one form two writers agree on.
    pub arguments: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::oracle) enum VoiceProtocol {
    GptLive,
    Gemini,
    ElevenLabs,
}

impl VoiceProtocol {
    pub(in crate::oracle) fn adapted(self) -> bool {
        self != Self::GptLive
    }
}

