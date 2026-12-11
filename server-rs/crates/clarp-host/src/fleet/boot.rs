//! Fleet startup, store loading, shared agent setup, and phased agent-thread booting.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, mpsc};

use clarp_actor::Profile;
use clarp_kernel::devices::{PushBook, PushRow};
use clarp_kernel::helpers;
use clarp_kernel::launch_directories::{self as launches, Ledger, Owners};
use clarp_kernel::personas::{Book, Look, Made};
use clarp_ports::kv::KeyValue;
use tokio::sync::watch;

use crate::agent::{self, Setup};
use crate::pairing::Device;

use super::directory::apart;
use super::{
    AGENTS, AgentRecord, DEVICES, Directory, FOCUS, Fleet, FleetEpochs, FleetHandle, JOBS,
    LAUNCH_USAGE, LOOKS, Member, PEERS, PERSONAS, PUSH, Peer, SETTINGS, STOP_GRACE_MS, Works,
    backend_of, computer_jobs, delegations, non_empty, shelf,
};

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

pub(super) fn setup(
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
        gateway: works.config.gateway.clone(),
        org: works.org.clone(),
        org_url: works.config.org_url.clone(),
    })
}

pub(super) fn retire_goals(works: &Works, record: &AgentRecord, at: i64) -> Result<(), String> {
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
    let alive = Arc::new(());
    let fleet_db = works.config.data_dir.join("fleet.db");
    let kept_reader = (works.config.engine == "sqlite" && fleet_db.is_file())
        .then(|| super::handle::kept::FleetReader::new(fleet_db, Arc::downgrade(&alive)));
    let store = slow_kept_store(store);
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
        _alive: alive,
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
            kept_reader,
        },
        Unopened(unopened),
    ))
}

fn slow_kept_store(store: Box<dyn KeyValue>) -> Box<dyn KeyValue> {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CLARP_TEST_APPEND_DELAY_MS")
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
    {
        return Box::new(SlowKeepStore {
            inner: store,
            delay: std::time::Duration::from_millis(ms),
        });
    }
    store
}

#[cfg(debug_assertions)]
struct SlowKeepStore {
    inner: Box<dyn KeyValue>,
    delay: std::time::Duration,
}

#[cfg(debug_assertions)]
impl KeyValue for SlowKeepStore {
    fn get(&self, table: &str, key: &str) -> Result<Option<Vec<u8>>, clarp_ports::kv::StoreError> {
        self.inner.get(table, key)
    }

    fn put(&mut self, table: &str, key: &str, value: &[u8]) -> Result<(), clarp_ports::kv::StoreError> {
        if table.starts_with("kept.") {
            std::thread::sleep(self.delay);
        }
        self.inner.put(table, key, value)
    }

    fn put_together(
        &mut self,
        writes: &[clarp_ports::kv::Write],
    ) -> Result<(), clarp_ports::kv::StoreError> {
        if writes.iter().any(|(table, _, _)| table.starts_with("kept.")) {
            std::thread::sleep(self.delay);
        }
        self.inner.put_together(writes)
    }

    fn delete(&mut self, table: &str, key: &str) -> Result<bool, clarp_ports::kv::StoreError> {
        if table.starts_with("kept.") {
            std::thread::sleep(self.delay);
        }
        self.inner.delete(table, key)
    }

    fn list(&self, table: &str) -> Result<Vec<(String, Vec<u8>)>, clarp_ports::kv::StoreError> {
        self.inner.list(table)
    }

    fn maintain(&mut self) -> Result<(), clarp_ports::kv::StoreError> {
        self.inner.maintain()
    }
}

pub(super) fn read_opening_audio(
    store: &dyn KeyValue,
    agent: &str,
    turn: u64,
) -> Result<Option<Vec<u8>>, clarp_ports::kv::StoreError> {
    match clarp_kernel::rings::binding::key(agent, turn) {
        Some(key) => store.get(&shelf("opening_by_turn"), &key),
        None => Ok(None),
    }
}
