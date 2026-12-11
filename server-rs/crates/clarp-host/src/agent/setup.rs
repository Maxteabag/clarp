//! Worker construction, setup record application, and goal/artifact projection helpers.

use super::*;

pub(super) struct SpeaksGuard {
    speaks: Speaks,
    agent_id: String,
}

impl Drop for SpeaksGuard {
    fn drop(&mut self) {
        self.speaks.counted(&self.agent_id, &[]);
    }
}

impl Worker {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        setup: Setup,
        tx: mpsc::Sender<Ask>,
        view: watch::Sender<Arc<View>>,
        slot: Arc<Mutex<ChannelState>>,
        close: Arc<CloseState>,
        alive: Arc<AtomicI64>,
        glance: Arc<GlanceSlot>,
        route: Arc<tokio::sync::Mutex<bool>>,
        log_maintenance: Arc<Mutex<()>>,
        committed_log: Arc<CommittedLogSlot>,
        glance_read: bool,
        idle_retire_at: Option<Instant>,
    ) -> Self {
        let now_ms = setup.clock.now_ms();
        let speaks_guard = SpeaksGuard {
            speaks: setup.speaks.clone(),
            agent_id: setup.record.agent_id.clone(),
        };
        Self {
            native: native_goal::Native::default(),
            claude_bypass: None,
            codex_bypass: None,
            exec_turn: None,
            steer_pending: Vec::new(),
            muse: muse_lane::State::default(),
            opencode: opencode_lane::OpenCode::default(),
            setup,
            actor: None,
            tx,
            view,
            told: None,
            passed: Vec::new(),
            held: None,
            followups: None,
            pooled: None,
            terminals: 0,
            behind_terminal: None,
            launches: launcher::Launches::default(),
            let_go_by_hand: false,
            queue_edit: None,
            lane_word: None,
            takeover_wait: VecDeque::new(),
            newest: None,
            listed_preview: None,
            visible_previews: Default::default(),
            ended: None,
            finished: None,
            transcript_sent: None,
            transcript_told: None,
            helper_change_session: None,
            transcript_due: None,
            jobs_told: BTreeMap::new(),
            jobs_alerted: BTreeSet::new(),
            born_ms: now_ms,
            helper_rows: Default::default(),
            helper_source: Some(Default::default()),
            helper_clock: Default::default(),
            provider_requested: false,
            provider_retry_at: None,
            network_checks: Arc::default(),
            historical_reading: false,
            historical_sources: BTreeMap::new(),
            helper_generation: 0,
            helper_owner: None,
            jobs_checked: Instant::now(),
            goals_looked_at: 0,
            books: Arc::default(),
            speech: Arc::default(),
            playback_to_mirror: None,
            artifacts_told: BTreeMap::new(),
            clock_seen: (Instant::now(), now_ms),
            stall: Stall::default(),
            alive,
            glance: GlanceProducer(glance),
            route,
            slot,
            close,
            log_maintenance,
            idle_retire_at,
            _speaks_guard: speaks_guard,
            glance_read,
            glanced: None,
            glanced_at_ms: 0,
            glanced_books: None,
            committed_log,
            gateway_cancels: BTreeMap::new(),
        }
    }
}

#[derive(Default)]
pub(in crate::agent) struct Stall {
    pub(in crate::agent) queue_revision: Option<u64>,
    pub(in crate::agent) oldest_user: Option<i64>,
    pub(in crate::agent) due: Option<i64>,
    pub(in crate::agent) since: Option<i64>,
}

/// Applies a fleet record amendment onto [`Setup`], shared between live workers and dormant
/// archived agents. Returns `(reopen_actor, model, effort, told)`.
pub(super) fn apply_record_to_setup(
    setup: &mut Setup,
    record: AgentRecord,
) -> (
    bool,
    Option<String>,
    Option<String>,
    Option<clarp_kernel::told::Told>,
) {
    let (model, effort) = (non_empty(&record.model), non_empty(&record.effort));
    let told = Some(setup.telling.of(&record));
    setup.profile.model.clone_from(&model);
    setup.profile.effort.clone_from(&effort);
    setup.profile.told.clone_from(&told);
    let was = &setup.record;
    let another = record.backend != was.backend;
    let moved = record.cwd != was.cwd || record.conversation_id != was.conversation_id;
    let rebound = (record.codex_home != was.codex_home
        || record.codex_provider != was.codex_provider
        || record.agy_home != was.agy_home
        || record.agy_provider != was.agy_provider)
        && !another;
    let mut reopen = false;
    if let Some(backend) = clarp_backend::by_id(&record.backend).filter(|_| another) {
        setup.backend = match crate::fleet::backend_of(&record) {
            Ok(bound) => bound,
            Err(why) => {
                eprintln!("clarp-host: {why}; it starts no turn until it is put right");
                backend
            }
        };
        reopen = true;
    }
    if rebound {
        match crate::fleet::backend_of(&record) {
            Ok(backend) => setup.backend = backend,
            Err(why) => eprintln!("clarp-host: {why}; it starts no turn until it is put right"),
        }
        reopen = true;
    }
    if moved {
        setup.profile.cwd = std::path::PathBuf::from(&record.cwd);
        setup
            .profile
            .conversation_id
            .clone_from(&record.conversation_id);
        reopen = true;
    }
    setup.record = record;
    (reopen, model, effort, told)
}

/// The view the owner reads this agent's chat in, by the setting kept with the queue.
pub(super) fn chat_view(setup: &Setup) -> clarp_kernel::chat_view::View {
    setup
        .hub
        .queue_directory()
        .as_deref()
        .map(|directory| crate::chat_view::preference(directory, &setup.record.agent_id))
        .unwrap_or_default()
}

/// The id of the message a goal's owner is woken with, from the wake's own id: it is a
/// message to the agent like any other.
pub(super) fn wake_message_id(request_id: &str) -> String {
    format!("u-{request_id}")
}

/// A turn that ended, as the goals are told of it. A turn that was taken back before it
/// started is nothing the agent did.
pub(super) fn seen_end(last: &Settled) -> Option<TurnSeen> {
    let (outcome, message) = match &last.outcome {
        Outcome::Completed => ("completed", String::new()),
        Outcome::Failed { reason, .. } => ("failed", reason.clone()),
        Outcome::Interrupted { reason } => ("interrupted", reason.clone()),
        Outcome::Stopped { by, .. } => ("interrupted", format!("Stopped by {by}")),
        Outcome::Withdrawn { .. } | Outcome::Replaced { .. } => return None,
    };
    Some(TurnSeen {
        outcome: outcome.to_string(),
        started: last.started_at_ms.is_some(),
        ended_at_ms: last.ended_at_ms,
        code: String::new(),
        message,
    })
}

/// What of an artifact a client is told when it changes: when it was last changed, what its
/// user did with it, and where its request or latest HTML form answer stands.
#[derive(PartialEq, Eq)]
pub(super) struct ToldArtifact {
    updated_at: i64,
    by_user: [Option<i64>; 3],
    request: Option<(i64, bool)>,
    latest_html_answer: Option<(usize, bool)>,
}

pub(super) fn told_artifact(artifact: &Artifact) -> ToldArtifact {
    let request = artifact
        .decision
        .as_ref()
        .map(|decision| (decision.revision, decision.delivery_pending()));
    let by_user = [
        artifact.pinned_at,
        artifact.archived_at,
        artifact.deleted_at,
    ];
    // Any form's latest answer: a render spec's held answer that goes to its agent is told too.
    let latest_html_answer = artifact
        .submissions
        .last()
        .map(|answer| (artifact.submissions.len(), answer.delivered_at.is_some()));
    ToldArtifact {
        updated_at: artifact.updated_at,
        by_user,
        request,
        latest_html_answer,
    }
}

pub(super) fn kept_goal(change: &GoalChange) -> Kept<'_> {
    Kept {
        goal: Some(change),
        ..Kept::default()
    }
}

/// The artifact a plan is shown as in the apps, as a change of the plan leaves it: made
/// with the plan, under the title the plan was given, and following its state from then on.
pub(super) fn plan_shown(
    actor: &Actor,
    record: &AgentRecord,
    change: &GoalChange,
    title: Option<&str>,
    now_ms: i64,
) -> Option<Artifact> {
    let maker = Maker {
        agent_id: &record.agent_id,
        session: &record.session,
        persona: &record.persona,
    };
    let mut ctx = Ctx {
        now_ms,
        token_hex: &mut ids::hex,
        // An id of twelve random bytes is nobody else's.
        taken: &|_| false,
        published: actor.media(),
        elsewhere: &|_| false,
        page: &|_| None,
    };
    let given = title.unwrap_or(&change.plan.title);
    actor
        .artifacts()
        .plan_synced(maker, &change.plan, given, title.is_some(), &mut ctx)
        .ok()
}

/// Writes a change of a goal and, with it, the artifact its plan is shown as.
pub(super) fn keep_goal(
    actor: &mut Actor,
    record: &AgentRecord,
    change: &GoalChange,
    title: Option<&str>,
    author: clarp_kernel::goals::ledger::Author,
    now_ms: i64,
) -> Result<Outputs, ActorError> {
    let shown = plan_shown(actor, record, change, title, now_ms);
    let kept = Kept {
        goal: Some(change),
        author,
        artifacts: shown.as_slice(),
        ..Kept::default()
    };
    actor.keep(&kept, now_ms)
}

/// Why a goal is bound to another conversation after its tool let go of the one it was
/// bound to: the Python Host's words for it.
pub(super) const CARRIED: &str = "Antigravity pruned the conversation; Clarp continued it in a new one that \
                       opens with its record of the old one";

/// Asks an agent's book of goals something, with the world around it as its actor has it.
pub(super) fn with_goals<T>(
    actor: &Actor,
    now_ms: i64,
    ask: impl FnOnce(&GoalBook, &mut World<'_>) -> T,
) -> T {
    let status = actor.status();
    let jobs = actor.jobs();
    ask(
        actor.goals(),
        &mut World {
            now_ms,
            native_session: status.backend_session.as_deref().unwrap_or(""),
            queue_revision: status.queue_revision,
            token_hex: &mut ids::hex,
            has_job: &|id, generation| jobs.get(id).is_some_and(|job| job.generation == generation),
        },
    )
}

pub(super) fn unavailable(error: &ActorError) -> Unavailable {
    use clarp_kernel::{agent::Refusal, journal::JournalError};
    match error {
        ActorError::Journal(JournalError::Refused(
            why @ (Refusal::Moved(_) | Refusal::AlreadyMoved(_)),
        )) => Unavailable::move_refusal(why.clone()),
        _ => Unavailable::new(error.to_string()),
    }
}
