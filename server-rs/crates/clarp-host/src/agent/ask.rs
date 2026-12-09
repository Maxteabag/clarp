use super::*;

pub(super) enum Ask {
    /// What the launch of a Claude lane's turn asks of the agent's thread.
    ClaudeLane(claude_lane::Ask),
    /// A Codex chat turn found no lane place free and reached no lane: it runs in a process of
    /// its own (issue 786).
    CodexLaneFull(Box<ShimOrder>),
    NativeGoal {
        action: clarp_shim::codex_lane::GoalAction,
        objective: String,
        answer: native_goal::GoalAnswer,
    },
    NativeGoalReply {
        result: Result<clarp_shim::codex_lane::Snapshot, String>,
        answer: Option<native_goal::GoalAnswer>,
    },
    NativeGoalSeen(clarp_shim::codex_lane::Snapshot),
    NativeGoalWatchLost,
    NativeGoalReconciled(Result<clarp_shim::codex_lane::Snapshot, String>),
    NativeGoalRetired {
        thread: String,
        released: bool,
    },
    /// The Muse lane did not take this attempt, and nothing of it reached Muse: it runs on exec.
    MuseMissed(Box<ShimOrder>),
    /// An exec turn of a Muse agent is gone: the lane may take the session.
    MuseTake,
    /// The Muse lane's take of the session answered.
    MuseTaken,
    /// The OpenCode lane refused an attempt before anything reached OpenCode: it runs on its
    /// own server.
    OpenCodeOwnServer(Box<ShimOrder>),
    SetMove {
        to: Option<clarp_kernel::agent_moves::Target>,
        answer: Answer<clarp_kernel::agent_moves::Receipt>,
    },
    LaunchPermit {
        turn: TurnId,
        attempt: u32,
        answer: mpsc::SyncSender<bool>,
    },
    RefreshTelling,
    Bookkeeping {
        cmd: crate::bookkeeping::Command,
        answer: Answer<ToolAnswer>,
    },
    Delegation {
        command: DelegationCommand,
        answer: mpsc::Sender<Result<DelegationState, Unavailable>>,
    },
    VisitProvider(String),
    ExpireProviderLinks(String),
    HistoricalRead {
        source: Box<crate::helper_source::HelperSource>,
        visit: Option<clarp_kernel::provider_tasks::Visit>,
        generation: u64,
    },
    HelperRead {
        source: Box<crate::helper_source::HelperSource>,
        session: String,
        cwd: String,
        generation: u64,
        provider: Option<clarp_kernel::provider_tasks::Visit>,
        more_helpers: bool,
        changed: bool,
    },
    Send {
        reservation: Option<Value>,
        message: Message,
        admission: Admission,
        /// Whether it is another agent's, and whether its caller named its trace.
        marks: clarp_actor::Marks,
        /// What the owner's send does while the agent works (feature `send_while_busy`).
        while_busy: Busy,
        answer: Answer<Result<Sent, clarp_actor::TraceTaken>>,
    },
    /// A note the agent leaves for its user from its running turn: what became of it, and the
    /// user's notification of it when one was made (`Err`: why nobody was told).
    LeaveNote {
        turn: u64,
        id: String,
        text: String,
        answer: Answer<(clarp_actor::Noted, Option<Result<Value, String>>)>,
    },
    Stop {
        by: Control,
        start_waiting: bool,
        /// A turn of the agent's conversation fork that runs is stopped instead, alone.
        fork_first: bool,
        answer: Answer<Stopped>,
    },
    /// A turn nothing runs is looked for and given back, and a note of who and why is kept.
    Repair {
        by: Control,
        answer: Answer<()>,
    },
    /// Answers whether the mailbox was held, and where the queue stands after.
    Resume {
        by: String,
        answer: Answer<(bool, QueueState)>,
    },
    /// Starts the agent again: its next turn begins a conversation with its tool, and its
    /// conversation begins anew. Answers whether it was: not while a turn of it runs.
    StartAgain {
        answer: Answer<bool>,
    },
    /// Rotates the agent's live `log.db` to a brand-new `conversation_id`, retiring any kept
    /// backend lane, preserving durable contact books (goals, artifacts, media), and seeding
    /// fresh, compacted, or restored session state atomically on the agent's thread.
    RotateSession {
        conversation_id: String,
        seed: SessionSeed,
        answer: Answer<Result<RotatedSession, RotateRefused>>,
    },
    /// What waits, in the order it will run.
    Queue {
        answer: Answer<(Vec<Waiting>, QueueState)>,
    },
    Experience {
        since: i64,
        now: i64,
        answer: Answer<crate::experience_watch::AgentFacts>,
    },
    /// What became of the turn that answers a message, by the message's id.
    OpeningRow {
        id: String,
        answer: Answer<Value>,
    },
    Fate {
        message_id: String,
        answer: Answer<TurnFate>,
    },
    UnrunRequest {
        message_id: String,
        requester: String,
        answer: Answer<Option<String>>,
    },
    /// Where one of the agent's turns stands, by its number.
    Standing {
        turn: u64,
        answer: Answer<Standing>,
    },
    /// The trace of one of the agent's turns, when it is the running one now.
    RunningTrace {
        turn: u64,
        answer: Answer<Option<String>>,
    },
    /// Everything that is shown of the agent's turn as it runs: what `GET /live` answers.
    Shown {
        answer: Answer<Value>,
    },
    /// What was said in the conversation, up to `most` signs of its end and one more thing
    /// ([`clarp_actor::Actor::said_so_far`]).
    SaidSoFar {
        most: usize,
        answer: Answer<Vec<clarp_backend::transit::Said>>,
    },
    TransitHold {
        held: bool,
        answer: Answer<()>,
    },
    /// Go on with another tool, carrying the conversation ([`crate::agent_transit`]).
    ChangeTool {
        change: crate::agent_transit::Change,
        answer: Answer<Result<crate::agent_transit::Changed, crate::agent_transit::Refused>>,
    },
    /// Take over the conversation the agent had on another Host. Answers how many rows came,
    /// or why it cannot be done.
    Import {
        from: String,
        backend_session: Option<String>,
        rows: Vec<ImportedRow>,
        answer: Answer<Result<usize, String>>,
    },
    /// Begin with a session the agent's tool kept on this machine. Answers how many rows
    /// came, or why it cannot be done.
    TakeUp {
        helpers: Option<Box<crate::helper_source::HelperSource>>,
        session: String,
        rows: Vec<ImportedRow>,
        answer: Answer<Result<usize, String>>,
    },
    Withdraw {
        turn: TurnId,
        by: String,
        answer: Answer<(bool, QueueState)>,
    },
    /// Send one waiting message now, past whatever holds the mailbox.
    SendNow {
        turn: TurnId,
        by: String,
        /// Whether it is answered aloud, where the app says it now.
        speak: Option<bool>,
        answer: Answer<ByHand>,
    },
    /// The owner's waiting message is read into the running turn now (issue 867).
    Steer {
        turn: TurnId,
        answer: Answer<Steered>,
    },
    /// The owner's waiting message takes over the running turn (issue 867).
    TakeOver {
        turn: TurnId,
        by: String,
        answer: Answer<TakenOver>,
    },
    /// Change the words of a message that waits outside the conversation.
    Reword {
        turn: TurnId,
        text: String,
        /// Whether it is answered aloud, where the app says it now.
        speak: Option<bool>,
        answer: Answer<Reworded>,
    },
    /// The Host says something quiet in the conversation, once under its id.
    Note {
        id: String,
        text: String,
        answer: Answer<bool>,
    },
    KeeperEvents {
        plan: String,
        after: i64,
        answer: Answer<(i64, Vec<clarp_kernel::goals::ledger::Event>, bool)>,
    },
    GoalEvents {
        plan: String,
        after: i64,
        limit: usize,
        answer: Answer<(Vec<clarp_kernel::goals::ledger::Event>, bool)>,
    },
    /// Lazy read-only hydration of full goals/documents for a dormant agent whose `View` holds a
    /// slimmed `GoalBook`.
    GoalList {
        now_ms: i64,
        answer: Answer<Value>,
    },
    GoalShowForClient {
        now_ms: i64,
        answer: Answer<Value>,
    },
    GoalGet {
        plan_id: String,
        now_ms: i64,
        answer: Answer<Option<Value>>,
    },
    GoalReadDocument {
        plan_id: String,
        name: String,
        revision: Option<i64>,
        answer: Answer<Result<Value, String>>,
    },
    Tail {
        limit: usize,
        which: Which,
        answer: Answer<Page>,
    },
    After {
        revision: u64,
        limit: usize,
        which: Which,
        answer: Answer<Page>,
    },
    Before {
        id: String,
        limit: usize,
        which: Which,
        answer: Answer<Option<Page>>,
    },
    /// The agent's own label for what it is busy with beyond its turns. Empty takes it back.
    Label {
        text: String,
        answer: Answer<()>,
    },
    /// A label that outlived its time is taken back, if it is still the one set then.
    RetireLabel {
        set_at_ms: i64,
        answer: Answer<bool>,
    },
    /// Something asked of one of the agent's background jobs. The inner error is a command
    /// that makes no sense.
    Job {
        command: JobCommand,
        origin: Option<clarp_kernel::provider_tasks::RegistrationOrigin>,
        answer: Answer<Result<JobChange, JobRefusal>>,
    },
    /// The agent's goal tool was called about this agent's goals. Answers what it prints.
    Goal {
        ask: goaltool::Ask,
        caller: GoalCaller,
        answer: Answer<ToolAnswer>,
    },
    /// Something is asked of the agent's artifacts: one is made or changed, a request to
    /// the user is asked, answered, discarded or taken back.
    Artifact {
        want: Box<Want>,
        answer: Answer<Result<Done, Refused>>,
    },
    /// What the agent made and asked on the Host it comes from: each artifact as that Host
    /// showed it, a report with the versions it had. Answers how many there are now, or
    /// why one cannot be taken.
    TakeLibrary {
        artifacts: Vec<(Value, Vec<Value>)>,
        answer: Answer<Result<usize, String>>,
    },
    /// Holds the mailbox during a move or relaunch and stops a live turn.
    Hold {
        by: Control,
        answer: Answer<()>,
    },
    /// The plans the agent had on the Host it comes from, each as that Host showed it, with
    /// the documents of its goal. Answers how many there are now, or why one cannot be taken.
    TakePlans {
        source: String,
        plans: Vec<crate::edge::MovedPlan>,
        answer: Answer<Result<usize, String>>,
    },
    /// The agent published a file: its bytes are kept, and this is what is to be written
    /// of it.
    Publish {
        assets: Vec<Asset>,
        answer: Answer<()>,
    },
    /// The newest changes of a job, oldest first.
    JobRecord {
        id: String,
        answer: Answer<Option<Job>>,
    },
    JobTimeline {
        id: String,
        limit: usize,
        answer: Answer<Vec<JobRecord>>,
    },
    /// One thing of the conversation, by its id, as it is now.
    Row {
        id: String,
        answer: Answer<Option<Versioned>>,
    },
    /// The delivery fields of a `GET /log` answer, for the rows of its page.
    Delivery {
        turns: Vec<Value>,
        query: clarp_kernel::delivery::Query,
        scope: clarp_kernel::delivery::Scope,
        answer: Answer<(Vec<Value>, serde_json::Map<String, Value>)>,
    },
    /// The revision the conversation had at a time.
    RevisionAt {
        ts_ms: i64,
        answer: Answer<u64>,
    },
    /// The one that speaks takes the agent's next line. `None`: nothing of this agent's is
    /// to be said now.
    ClaimLine {
        answer: Answer<Option<ClaimedLine>>,
    },
    /// The line that was taken has a clip: its number and its file, the engine and the
    /// voice that are asked first, and the event the clip was announced with. Answers
    /// whether it was still that one's line.
    LineBegun {
        id: String,
        clip: (u64, String),
        asked: (String, String),
        event_id: Option<u64>,
        answer: Answer<bool>,
    },
    /// The one that took a line is done with it: the clip it made of it, when it made
    /// one, and how it ended. Answers whether it was still that one's line.
    LineEnded {
        id: String,
        clip: Option<u64>,
        outcome: Result<Spoke, String>,
        answer: Answer<bool>,
    },
    /// A clip that was held back is announced with this event. Answers whether the agent
    /// has that clip.
    LineAnnounced {
        clip: u64,
        event_id: u64,
        /// To be played whichever agent is open.
        across: bool,
        answer: Answer<bool>,
    },
    /// The desk has kept a receipt. Copy its latest playback state when speech drains.
    MirrorPlayback(Arc<Receipts>),
    /// From a turn's thread: the live turn's spool may have grown.
    TakeoverHeld {
        offer: clarp_actor::takeover::Offer,
        held: clarp_shim::Held,
    },
    TransitCheckpointHeld {
        offer: clarp_actor::takeover::TransitOffer,
        held: clarp_shim::Held,
    },
    SpoolChanged,
    /// From a turn's thread: nothing answers at the shim of this attempt of the turn any more.
    ShimGone {
        turn: TurnId,
        attempt: u32,
    },
    /// From a turn's thread: no shim could be started for this attempt of the turn. With
    /// `opening_tries`, a call's opening gave up after that many tries.
    LaunchFailed {
        turn: TurnId,
        attempt: u32,
        reason: String,
        opening_tries: Option<u32>,
    },
    /// From the fleet: the user changed something about the agent. This is the agent as it
    /// now is. Nobody is refused: `taken` is done when the thread has it.
    Amended {
        record: Box<AgentRecord>,
        taken: oneshot::Sender<()>,
    },
    /// The login of the agent's tool has changed: a turn that waits for an account is tried
    /// on the one that is there now.
    LoginChanged,
    /// From a check of the network for an attempt of a turn that waits for it: whether this
    /// machine reaches the provider of the agent's tool.
    NetworkChecked {
        turn: TurnId,
        attempts: u32,
        up: bool,
    },
    /// A terminal on the agent's own tool is to be opened: what the tool is started with
    /// there, of what the agent's turns are started with.
    TerminalFacts {
        answer: Answer<TerminalFacts>,
    },
    OpenTerminal {
        answer: Answer<TerminalLease>,
    },
    /// A terminal on the agent's own tool was opened, or closed. While one is open no
    /// turn's tool is started: two processes on one conversation would spoil it.
    Terminal {
        open: bool,
    },
    /// From the pool of the tool's accounts: nothing of the agent's turn may run while
    /// another login is put in place.
    AccountStop,
    /// From the pool: the agent's turn, which waited for an account, is taken up.
    AccountBack,
    /// From the pool: the agent's turn, which waited for an account whose plan offers its
    /// model, ends with what the provider said.
    AccountEnd,
    /// From the pool: the agent's turn waits for an account that serves its model, while
    /// the rest of the pool works.
    AccountHeld,
    /// From the explainer of the use of tools: fields to put on an item of what is shown.
    Explained {
        item: String,
        fields: Value,
    },
    /// The agent was removed: the thread ends.
    Close(CloseReply),
}

impl Ask {
    /// The name of the request, for the journal line of one that held the thread long.
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::ClaudeLane(..) => "ClaudeLane",
            Self::CodexLaneFull(..) => "CodexLaneFull",
            Self::MuseMissed(..) => "MuseMissed",
            Self::MuseTake => "MuseTake",
            Self::MuseTaken => "MuseTaken",
            Self::NativeGoal { .. } => "NativeGoal",
            Self::NativeGoalReply { .. } => "NativeGoalReply",
            Self::NativeGoalSeen(..) => "NativeGoalSeen",
            Self::NativeGoalWatchLost => "NativeGoalWatchLost",
            Self::NativeGoalReconciled(..) => "NativeGoalReconciled",
            Self::NativeGoalRetired { .. } => "NativeGoalRetired",
            Self::OpenCodeOwnServer(..) => "OpenCodeOwnServer",
            Self::SetMove { .. } => "SetMove",
            Self::LaunchPermit { .. } => "LaunchPermit",
            Self::RefreshTelling => "RefreshTelling",
            Self::Bookkeeping { .. } => "Bookkeeping",
            Self::Delegation { .. } => "Delegation",
            Self::VisitProvider(..) => "VisitProvider",
            Self::ExpireProviderLinks(..) => "ExpireProviderLinks",
            Self::HistoricalRead { .. } => "HistoricalRead",
            Self::HelperRead { .. } => "HelperRead",
            Self::Send { .. } => "Send",
            Self::LeaveNote { .. } => "LeaveNote",
            Self::Stop { .. } => "Stop",
            Self::Repair { .. } => "Repair",
            Self::Resume { .. } => "Resume",
            Self::StartAgain { .. } => "StartAgain",
            Self::RotateSession { .. } => "RotateSession",
            Self::Queue { .. } => "Queue",
            Self::Experience { .. } => "Experience",
            Self::OpeningRow { .. } => "OpeningRow",
            Self::Fate { .. } => "Fate",
            Self::UnrunRequest { .. } => "UnrunRequest",
            Self::Standing { .. } => "Standing",
            Self::RunningTrace { .. } => "RunningTrace",
            Self::Shown { .. } => "Shown",
            Self::SaidSoFar { .. } => "SaidSoFar",
            Self::ChangeTool { .. } => "ChangeTool",
            Self::TransitHold { .. } => "TransitHold",
            Self::Import { .. } => "Import",
            Self::TakeUp { .. } => "TakeUp",
            Self::Withdraw { .. } => "Withdraw",
            Self::SendNow { .. } => "SendNow",
            Self::TakeOver { .. } => "TakeOver",
            Self::Steer { .. } => "Steer",
            Self::Reword { .. } => "Reword",
            Self::Note { .. } => "Note",
            Self::KeeperEvents { .. } => "KeeperEvents",
            Self::GoalEvents { .. } => "GoalEvents",
            Self::GoalList { .. } => "GoalList",
            Self::GoalShowForClient { .. } => "GoalShowForClient",
            Self::GoalGet { .. } => "GoalGet",
            Self::GoalReadDocument { .. } => "GoalReadDocument",
            Self::Tail { .. } => "Tail",
            Self::After { .. } => "After",
            Self::Before { .. } => "Before",
            Self::Label { .. } => "Label",
            Self::RetireLabel { .. } => "RetireLabel",
            Self::Job { .. } => "Job",
            Self::Goal { .. } => "Goal",
            Self::Artifact { .. } => "Artifact",
            Self::TakeLibrary { .. } => "TakeLibrary",
            Self::Hold { .. } => "Hold",
            Self::TakePlans { .. } => "TakePlans",
            Self::Publish { .. } => "Publish",
            Self::JobRecord { .. } => "JobRecord",
            Self::JobTimeline { .. } => "JobTimeline",
            Self::Row { .. } => "Row",
            Self::Delivery { .. } => "Delivery",
            Self::RevisionAt { .. } => "RevisionAt",
            Self::ClaimLine { .. } => "ClaimLine",
            Self::LineBegun { .. } => "LineBegun",
            Self::LineEnded { .. } => "LineEnded",
            Self::LineAnnounced { .. } => "LineAnnounced",
            Self::MirrorPlayback(_) => "MirrorPlayback",
            Self::TakeoverHeld { .. } => "TakeoverHeld",
            Self::TransitCheckpointHeld { .. } => "TransitCheckpointHeld",
            Self::SpoolChanged => "SpoolChanged",
            Self::ShimGone { .. } => "ShimGone",
            Self::LaunchFailed { .. } => "LaunchFailed",
            Self::Amended { .. } => "Amended",
            Self::LoginChanged => "LoginChanged",
            Self::NetworkChecked { .. } => "NetworkChecked",
            Self::TerminalFacts { .. } => "TerminalFacts",
            Self::OpenTerminal { .. } => "OpenTerminal",
            Self::Terminal { .. } => "Terminal",
            Self::AccountStop => "AccountStop",
            Self::AccountBack => "AccountBack",
            Self::AccountEnd => "AccountEnd",
            Self::AccountHeld => "AccountHeld",
            Self::Explained { .. } => "Explained",
            Self::Close(..) => "Close",
        }
    }

    /// Whether handling this request represents real agent activity that should extend the
    /// idle retirement countdown. Passive background provider polling, fleet broadcasts, and
    /// pure read-only probes must not keep an idle worker thread pinned awake indefinitely;
    /// `Ask::Amended` manages `idle_retire_at` explicitly inside `Worker::amended`.
    pub(super) fn resets_idle_retire(&self) -> bool {
        !matches!(
            self,
            Self::Amended { .. }
                | Self::VisitProvider(_)
                | Self::ExpireProviderLinks(_)
                | Self::HistoricalRead { .. }
                | Self::HelperRead { .. }
                | Self::RefreshTelling
                | Self::LoginChanged
                | Self::AccountBack
                | Self::AccountHeld
                | Self::AccountEnd
                | Self::Explained { .. }
                | Self::Experience { .. }
                | Self::Queue { .. }
                | Self::OpeningRow { .. }
                | Self::Fate { .. }
                | Self::UnrunRequest { .. }
                | Self::Standing { .. }
                | Self::RunningTrace { .. }
                | Self::Shown { .. }
                | Self::SaidSoFar { .. }
                | Self::KeeperEvents { .. }
                | Self::GoalEvents { .. }
                | Self::GoalList { .. }
                | Self::GoalShowForClient { .. }
                | Self::GoalGet { .. }
                | Self::GoalReadDocument { .. }
                | Self::Tail { .. }
                | Self::After { .. }
                | Self::Before { .. }
                | Self::JobRecord { .. }
                | Self::JobTimeline { .. }
                | Self::Row { .. }
                | Self::Delivery { .. }
                | Self::RevisionAt { .. }
                | Self::TerminalFacts { .. }
                | Self::Delegation {
                    command: DelegationCommand::Inspect(_)
                        | DelegationCommand::Applied(..)
                        | DelegationCommand::Baseline(_)
                        | DelegationCommand::ListenerRead(..),
                    ..
                }
        )
    }
}

