//! Making an agent: its handle and its thread's worker, before the thread starts.

use super::*;

/// Starts an agent's thread. The agent is opened on that thread, not here.
pub fn spawn(setup: Setup) -> AgentHandle {
    let (handle, unopened) = prepare(setup);
    unopened.begin();
    handle
}

/// An agent whose handle is there and whose thread is not started yet: what is asked of it
/// waits in its mailbox, as for any agent still being opened (issue 935).
pub struct Unopened {
    pub(super) worker: Worker,
    pub(super) rx: mpsc::Receiver<Ask>,
}

impl Unopened {
    /// Starts the agent's thread, which reads it and then opens it.
    pub fn begin(self) {
        let Self { worker, rx } = self;
        let name = format!("agent-{}", worker.setup.record.session);
        let spawned = std::thread::Builder::new()
            .name(name)
            .spawn(move || worker.run(&rx));
        if let Err(error) = spawned {
            eprintln!("clarp-host: an agent's thread could not be started: {error}");
        }
    }

    /// Sort key for boot opening: non-janitors before janitors, newest `log.db` mtime first,
    /// breaking ties by newest `created_at_ms`.
    pub(crate) fn boot_sort_key(&self) -> (bool, std::cmp::Reverse<u64>, std::cmp::Reverse<i64>) {
        let log_mtime_ms = std::fs::metadata(self.worker.setup.profile.dir.join("log.db"))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |dur| u64::try_from(dur.as_millis()).unwrap_or(u64::MAX));
        (
            self.worker.setup.record.is_janitor,
            std::cmp::Reverse(log_mtime_ms),
            std::cmp::Reverse(self.worker.setup.record.created_at_ms),
        )
    }

    /// Marks the initial read-only glance absent upfront so early boot requests queue directly
    /// onto the agent's mailbox while the bounded boot opener opens its log directly.
    pub(crate) fn clear_glance(&self) {
        self.worker.glance.set(None);
    }

    /// Phase 1 fast path: if this agent has a valid persisted `boot-view.json`, publishes its
    /// authoritative `View` and parks it straight into [`ChannelState::Dormant`] without opening
    /// `log.db`. Returns `None` if handled, or `Some(self)` on cache miss for Phase 2.
    pub(crate) fn try_fast_boot_cached(self) -> Option<Self> {
        let Self { mut worker, rx } = self;
        worker.glance_read = true;
        worker.glance.set(None);
        let slot = worker.slot.clone();
        let close = worker.close.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || match worker
            .try_boot_from_cached_view(&rx)
        {
            FastBoot::Parked => None,
            FastBoot::Spawn(stay, pending_ask) => {
                stay.spawn_worker(rx, None, pending_ask.map(|ask| *ask));
                None
            }
            FastBoot::Miss(worker) => Some(Self {
                worker: *worker,
                rx,
            }),
        }));
        match outcome {
            Ok(miss) => miss,
            Err(_) => {
                let mut state = close.lock();
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
                *state = Closing::Closed;
                close.changed.notify_all();
                None
            }
        }
    }

    /// Phase 2 boot path for agents that missed `boot-view.json`: opens `log.db` on a shared
    /// boot opener thread, parking idle agents straight into [`ChannelState::Dormant`] without
    /// spawning a dedicated OS thread or leaving their SQLite `log.db` open.
    pub(crate) fn open_for_boot_uncached(self, warm_budget: &AtomicUsize) {
        let Self { worker, rx } = self;
        let slot = worker.slot.clone();
        let close = worker.close.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            worker.boot_open_uncached(rx, warm_budget);
        }));
        if outcome.is_err() {
            let mut state = close.lock();
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
            *state = Closing::Closed;
            close.changed.notify_all();
        }
    }
}

/// Creates a handle for an archived agent without spawning an OS thread or opening its log.
/// The first active request (conversation read, send, restore, ...) lazily wakes a worker thread,
/// which retires back to dormant state once idle if the agent remains archived.
pub fn dormant(setup: Setup) -> AgentHandle {
    let (view_tx, view) = watch::channel(Arc::new(View {
        team_activity_ms: setup.record.created_at_ms,
        last_real_message_ms: 0,
        native_goal: None,
        latest_turn_start: 0,
        latest_turn_activity: None,
        stalled_since: None,
        status: never_ran(),
        newest: None,
        visible_previews: Default::default(),
        working: None,
        can_leave_note: false,
        ended: None,
        finished: None,
        backend: setup.backend.id(),
        jobs: Vec::new(),
        provider_mirrors: BTreeMap::new(),
        provider_bindings: Vec::new(),
        books: Arc::default(),
        speech: Arc::default(),
        broken: None,
        owner_waits: Default::default(),
        glanced: true,
    }));
    let glance = Arc::new(GlanceSlot(watch::Sender::new(Glanced::Gone)));
    let route = Arc::new(tokio::sync::Mutex::new(true));
    let slot = Arc::new(Mutex::new(ChannelState::Dormant(Box::new(Dormant {
        setup,
        view_tx,
        books: None,
        dormant_log: None,
        experience_quiet_since_ms: None,
    }))));
    AgentHandle {
        slot,
        view,
        close: Arc::default(),
        alive: Arc::new(AtomicI64::new(0)),
        glance,
        route,
        log_maintenance: Arc::default(),
        committed_log: Arc::default(),
    }
}

/// An agent's handle, and its thread to be started.
pub fn prepare(setup: Setup) -> (AgentHandle, Unopened) {
    let (tx, rx) = mpsc::channel();
    let idle = never_ran();
    let (view_tx, view) = watch::channel(Arc::new(View {
        team_activity_ms: setup.record.created_at_ms,
        last_real_message_ms: 0,
        native_goal: None,
        latest_turn_start: 0,
        latest_turn_activity: None,
        stalled_since: None,
        status: idle,
        newest: None,
        visible_previews: Default::default(),
        working: None,
        can_leave_note: false,
        ended: None,
        finished: None,
        backend: setup.backend.id(),
        jobs: Vec::new(),
        provider_mirrors: BTreeMap::new(),
        provider_bindings: Vec::new(),
        books: Arc::default(),
        speech: Arc::default(),
        broken: Some(OPENING.to_string()),
        owner_waits: Default::default(),
        glanced: false,
    }));
    let alive = Arc::new(AtomicI64::new(0));
    let glance: Arc<GlanceSlot> = Arc::default();
    let route: Arc<tokio::sync::Mutex<bool>> = Arc::default();
    let close: Arc<CloseState> = Arc::default();
    let log_maintenance: Arc<Mutex<()>> = Arc::default();
    let committed_log: Arc<CommittedLogSlot> = Arc::default();
    let slot = Arc::new(Mutex::new(ChannelState::Running(tx.clone())));
    let retire_at = idle_retire_for(&setup.record);
    let worker = Worker::new(
        setup,
        tx,
        view_tx,
        slot.clone(),
        close.clone(),
        alive.clone(),
        glance.clone(),
        route.clone(),
        log_maintenance.clone(),
        committed_log.clone(),
        false,
        retire_at,
    );
    let handle = AgentHandle {
        slot,
        view,
        close,
        alive,
        glance,
        route,
        log_maintenance,
        committed_log,
    };
    (handle, Unopened { worker, rx })
}
