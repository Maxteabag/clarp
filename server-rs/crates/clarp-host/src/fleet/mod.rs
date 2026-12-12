//! The fleet: which agents this Host has.
//!
//! One thread owns the list. It is the only writer of the fleet's tables, and it publishes the
//! list as a whole whenever it changes, so that everyone else reads a list that is complete and
//! never waits for the fleet to find an agent.


mod amend_helpers;
mod ask;
use ask::Ask;
mod boot;
pub(crate) mod computer_jobs;
pub(crate) mod delegations;
mod directory;
mod handle;
mod lifecycle;
mod personas;
pub(crate) mod portrait_jobs;
mod records;
mod settings_devices;
mod voice_migration;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use clarp_kernel::devices::{self, PushBook, PushRow};
use clarp_kernel::jobs::{Job, JobChange, JobCommand};
use clarp_kernel::kept_portraits::Portrait;
use clarp_kernel::launch_directories::{self as launches, Ledger, Owners};
use clarp_kernel::personas::{Book, Look, Made, Owner};
use clarp_kernel::voice_names::Snapshot as VoiceCatalogue;
use clarp_ports::blobs::Blobs;
use clarp_ports::clock::Clock;
use clarp_ports::codec::CodecSet;
use clarp_ports::kv::KeyValue;
use clarp_ports::log::LogEngine;
use clarp_protocol::requests::CreateAgentRequest;
use tokio::sync::{oneshot, watch};

use crate::agent::{Answer, Unavailable};
use crate::config::Config;
use crate::hub::Hub;
use crate::launcher::Launcher;
use crate::pairing::{Device, Issued, Paired, PendingCode, Scope};
use crate::pusher::Pusher;
use crate::revisions::Revisions;
use crate::wire;

#[cfg(test)]
use crate::agent;
#[cfg(test)]
use std::collections::HashSet;
#[cfg(test)]
use std::path::{Path, PathBuf};

use boot::read_opening_audio;
pub use boot::{Unopened, read, start};
pub use computer_jobs::{ComputerJob, ComputerJobRefusal, JobOwner};
pub use directory::{Directory, doing};
pub use handle::FleetHandle;
use records::Amended;
pub(crate) use records::{
    AboveWork, Adopted, Peer, PersonaRemoval, VoiceMigration, admitted, backend_of, check_binding,
    non_empty,
};
pub use records::{
    AgentBinding, AgentRecord, Amend, ArchivedBy, ContactAsked, JanitorSeed, Left, Member,
    NotAmended, NotMade, PersonaSaid, PushRegistration, Pushed, Told, picture_name, shelf,
};

const LAUNCH_USAGE: &str = "launch-path-usage";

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


/// What a janitor's row says it is, where an agent's says `agent` and a helper's `helper`.
const JANITOR: &str = "janitor";
/// What the anonymous internal Oracle primary agent's row says it is.
const ORACLE_INTERNAL_ROLE: &str = "oracle_internal";
/// Focused system/personality instruction for Oracle's anonymous internal coordinator & investigator.
const ORACLE_INTERNAL_PERSONALITY: &str = "You are Oracle's anonymous internal coordinator and \
    investigator. Read files, run tools, investigate requests directly, and coordinate or \
    delegate to other Pod agents using pod-sessions and pod-agent-communication when \
    another agent owns the topic or can help. Keep answers concise and verified for voice relay; \
    never expose an internal session name.";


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
    pub org: crate::org::OrgState,
}

#[derive(Default)]
struct FleetEpochs {
    directory: AtomicU64,
    computer_jobs: AtomicU64,
    kept: AtomicU64,
    janitors_kept: AtomicU64,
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
    _alive: Arc<()>,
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
                    agent_issued,
                    device_name,
                    scope,
                    ttl_seconds,
                    answer,
                } => {
                    let _ = answer.send(Ok(self.issue(&device_name, scope, ttl_seconds, agent_issued)));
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
                Ask::ActiveComputerJobs { answer } => {
                    let _ = answer.send(Ok(self.computer_jobs.active_count()));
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
