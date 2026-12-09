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
