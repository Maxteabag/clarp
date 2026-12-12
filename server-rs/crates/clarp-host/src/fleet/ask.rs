//! Fleet actor request enum (`Ask`) and diagnostic name mapping.

use super::*;

pub(super) enum Ask {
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
        agent_issued: bool,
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
    ActiveComputerJobs {
        answer: Answer<usize>,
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
    pub(super) fn kind(&self) -> &'static str {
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
            Self::ActiveComputerJobs { .. } => "ActiveComputerJobs",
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


