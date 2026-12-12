//! Async and synchronous handle (`FleetHandle`) to the fleet writer thread.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use clarp_kernel::devices;
use clarp_kernel::jobs::{Job, JobChange, JobCommand};
use clarp_kernel::voice_names::Snapshot as VoiceCatalogue;
use clarp_protocol::requests::CreateAgentRequest;
use tokio::sync::{oneshot, watch};

use crate::agent::{Answer, Unavailable};
use crate::pairing::{Device, Issued, Paired, Scope};

use super::computer_jobs::{ComputerJob, ComputerJobRefusal, JobOwner};
use super::{
    Adopted, AgentRecord, Amend, Amended, Ask, ContactAsked, Directory, FleetEpochs, JanitorSeed,
    Left, NotAmended, NotMade, PersonaRemoval, PersonaSaid, PushRegistration, Pushed, Told,
    VoiceMigration, delegations, portrait_jobs, shelf,
};

/// The way to the fleet's thread, and the fleet as anyone may read it.
#[derive(Clone)]
pub struct FleetHandle {
    pub(crate) delegation_view: delegations::Rejoin,
    pub(crate) peer_snapshot: Arc<tokio::sync::Mutex<crate::peers::SnapshotCache>>,
    pub(super) tx: Arc<mpsc::Sender<Ask>>,
    pub(super) directory: Arc<watch::Receiver<Arc<Directory>>>,
    pub(super) epochs: Arc<FleetEpochs>,
    pub(super) log: crate::unkept::Log,
    pub(super) left_out: Arc<crate::kept::LeftOut>,
    pub(super) kept_reader: Option<kept::FleetReader>,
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

    pub(super) async fn ask<T>(&self, make: impl FnOnce(Answer<T>) -> Ask) -> Result<T, Unavailable> {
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
        self.issue_for(device_name, scope, ttl_seconds, false).await
    }

    pub(crate) async fn issue_for(
        &self,
        device_name: String,
        scope: Scope,
        ttl_seconds: i64,
        agent_issued: bool,
    ) -> Result<Result<Issued, String>, Unavailable> {
        self.ask(|answer| Ask::Issue {
            agent_issued,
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
}

#[path = "handle_kept.rs"]
pub(super) mod kept;
