use super::super::*;

impl AgentHandle {
    /// Takes the agent's next line to be said and says whether it answers the owner.
    pub(crate) async fn claim_line(&self) -> Result<Option<ClaimedLine>, Unavailable> {
        self.ask(|answer| Ask::ClaimLine { answer }).await
    }

    /// Writes that a line that was taken has a clip. Answers whether it was still the
    /// taker's line.
    pub fn line_begun(
        &self,
        id: String,
        clip: (u64, String),
        asked: (String, String),
        event_id: Option<u64>,
    ) -> impl Future<Output = Result<bool, Unavailable>> + use<> {
        // Enqueue before the Herald can release this clip. Waiting for the write
        // must not hold the Herald lock.
        let (answer, reply) = oneshot::channel();
        let queued = self.enqueue(Ask::LineBegun {
            id,
            clip,
            asked,
            event_id,
            answer,
        });
        async move {
            queued?;
            reply
                .await
                .map_err(|_| Unavailable::new("the agent did not answer".into()))?
        }
    }

    /// Writes how a line that was taken ended. Answers whether it was still the taker's.
    pub async fn line_ended(
        &self,
        id: String,
        clip: Option<u64>,
        outcome: Result<Spoke, String>,
    ) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::LineEnded {
            id,
            clip,
            outcome,
            answer,
        })
        .await
    }

    /// Records the announcement through its agent's writer after publishing it.
    pub fn line_announced(&self, clip: u64, event_id: u64, across: bool) {
        let (answer, _) = oneshot::channel();
        let _ = self.enqueue(Ask::LineAnnounced {
            clip,
            event_id,
            across,
            answer,
        });
    }

    pub(crate) fn mirror_playback(&self, book: Arc<Receipts>) {
        self.send_if_running(Ask::MirrorPlayback(book));
    }

    /// What the agent is doing, as it last said.
    /// Asks something of the agent's artifacts. The inner error is what the rules refuse.
    pub async fn artifact(&self, want: Want) -> Result<Result<Done, Refused>, Unavailable> {
        let want = Box::new(want);
        self.ask(|answer| Ask::Artifact { want, answer }).await
    }

    /// Gives the agent the library it had where it comes from. The inner error is an
    /// artifact that cannot be taken.
    pub async fn take_library(
        &self,
        artifacts: Vec<(Value, Vec<Value>)>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakeLibrary { artifacts, answer })
            .await
    }

    /// Holds the agent's mailbox: nothing starts by itself until it is resumed.
    pub async fn hold(&self, by: Control) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Hold { by, answer }).await
    }

    /// Gives the agent the plans it had where it comes from. The inner error is a plan
    /// that cannot be taken.
    pub(crate) async fn take_plans(
        &self,
        source: String,
        plans: Vec<crate::edge::MovedPlan>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakePlans {
            source,
            plans,
            answer,
        })
        .await
    }

    /// Writes a file the agent published into its log. Its bytes are kept already.
    pub async fn publish(&self, asset: Asset) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Publish {
            assets: vec![asset],
            answer,
        })
        .await
    }

    pub(crate) async fn publish_portraits(&self, assets: [Asset; 2]) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Publish {
            assets: Vec::from(assets),
            answer,
        })
        .await
    }

    /// Answers the goal tool from this agent's goals.
    pub(crate) async fn bookkeeping(
        &self,
        cmd: crate::bookkeeping::Command,
    ) -> Result<ToolAnswer, Unavailable> {
        self.ask(|answer| Ask::Bookkeeping { cmd, answer }).await
    }

    pub async fn goal(&self, ask: goaltool::Ask) -> Result<ToolAnswer, Unavailable> {
        self.goal_as(ask, GoalCaller::Default).await
    }
    pub async fn goal_as(
        &self,
        ask: goaltool::Ask,
        caller: GoalCaller,
    ) -> Result<ToolAnswer, Unavailable> {
        self.ask(|answer| Ask::Goal {
            ask,
            caller,
            answer,
        })
        .await
    }

    /// Reads the agent's full plan list, lazily waking a dormant agent only when its cached
    /// `GoalBook` is dehydrated or uninitialized (`glanced`).
    pub async fn goal_list(&self, now_ms: i64) -> Result<Value, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced && (view.books.goals.is_empty() || !view.books.goals.is_dehydrated()))
        {
            return Ok(view.books.goals.list(now_ms));
        }
        self.ask(|answer| Ask::GoalList { now_ms, answer }).await
    }

    /// Reads the agent's active or paused plan for client display, lazily waking a dormant agent
    /// only when it has an active/paused plan whose cached `GoalBook` is dehydrated (or `glanced`).
    pub async fn goal_show_for_client(&self, now_ms: i64) -> Result<Value, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (!view.books.goals.has_active_or_paused()
                    || !view.books.goals.active_or_paused_needs_hydration()))
        {
            return Ok(view.books.goals.show_for_client(now_ms));
        }
        self.ask(|answer| Ask::GoalShowForClient { now_ms, answer })
            .await
    }

    /// Reads one full plan by id, lazily waking a dormant agent only when it owns that plan and
    /// its cached `GoalBook` is dehydrated (or `glanced`).
    pub async fn goal_get(
        &self,
        plan_id: String,
        now_ms: i64,
    ) -> Result<Option<Value>, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (view.books.goals.plan(&plan_id).is_none()
                    || !view.books.goals.plan_needs_hydration(&plan_id)))
        {
            return Ok(view.books.goals.get(&plan_id, now_ms));
        }
        self.ask(|answer| Ask::GoalGet {
            plan_id,
            now_ms,
            answer,
        })
        .await
    }

    /// Reads one version of a goal's document, lazily waking a dormant agent only when it owns
    /// that plan and its cached documents are dehydrated (or `glanced`).
    pub async fn goal_read_document(
        &self,
        plan_id: String,
        name: String,
        revision: Option<i64>,
    ) -> Result<Result<Value, String>, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (view.books.goals.plan(&plan_id).is_none()
                    || !view.books.goals.documents_are_dehydrated()))
        {
            return Ok(view
                .books
                .goals
                .read(&plan_id, &name, revision)
                .map_err(|why| why.to_string()));
        }
        self.ask(|answer| Ask::GoalReadDocument {
            plan_id,
            name,
            revision,
            answer,
        })
        .await
    }

    pub fn view(&self) -> Arc<View> {
        self.view.borrow().clone()
    }

    /// Reads the cached `View` and current dormancy state without ever waking a dormant worker.
    pub fn peek_dormant_or_running<T>(&self, read: impl FnOnce(&View, bool) -> T) -> T {
        let view = self.view.borrow().clone();
        let dormant = self.is_dormant();
        read(&view, dormant)
    }

    /// Returns the agent's cached `Books` when its authoritative `View` is already loaded
    /// (whether running or parked in `Dormant`), without waking a dormant worker thread.
    pub fn books_if_loaded(&self) -> Option<Arc<Books>> {
        let view = self.view.borrow().clone();
        (view.broken.is_none() && !view.glanced).then(|| view.books.clone())
    }

    /// Tells the agent's thread what the agent now is: its name, whether it is muted or put
    /// away, its model. Does not wait; `taken` is done when the thread has it.
    pub fn amended(&self, record: AgentRecord, taken: oneshot::Sender<()>) {
        // Restore (unarchive) wakes a dormant agent; edits to an already-dormant archived agent
        // update its stored setup in place without spawning an OS thread.
        if record.archived_at_ms.is_none() {
            let _ = self.send_or_wake(Ask::Amended {
                record: Box::new(record),
                taken,
            });
            return;
        }
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *slot {
            ChannelState::Running(tx) => {
                let _ = tx.send(Ask::Amended {
                    record: Box::new(record),
                    taken,
                });
            }
            ChannelState::Dormant(dormant) => {
                let (reopen, _, _, _) = apply_record_to_setup(&mut dormant.setup, record);
                if reopen {
                    dormant.books = None;
                }
                let _ = taken.send(());
            }
            ChannelState::Closed => {}
        }
    }

    /// Tells the agent's thread that the login of its tool has changed. Does not wait.
    pub fn login_changed(&self) {
        self.send_if_running(Ask::LoginChanged);
    }

    /// What a terminal on the agent's own tool is started with.
    pub async fn terminal_facts(&self) -> Result<TerminalFacts, Unavailable> {
        self.ask(|answer| Ask::TerminalFacts { answer }).await
    }

    /// Tells the agent's thread that a terminal on its tool was opened, or closed. Does
    /// not wait.
    pub async fn open_terminal(&self) -> Result<TerminalLease, Unavailable> {
        self.ask(|answer| Ask::OpenTerminal { answer }).await
    }

    /// Tells the agent's thread that nothing of its tool may run for a while: the account
    /// is out, and another is about to be put in place. Does not wait.
    pub fn stop_for_an_account(&self) {
        self.send_if_running(Ask::AccountStop);
    }

    /// Tells the agent's thread that its turn, which waited for an account, is taken up.
    /// Does not wait.
    pub fn account_back(&self) {
        self.send_if_running(Ask::AccountBack);
    }

    /// Tells the agent's thread that its turn waits for an account that serves its model,
    /// while the account now active serves the other turns of the tool. Does not wait.
    pub fn account_held(&self) {
        self.send_if_running(Ask::AccountHeld);
    }

    /// Tells the agent's thread that its turn, which waited for an account whose plan
    /// offers its model, ends: there is none. Does not wait.
    pub fn account_end(&self) {
        self.send_if_running(Ask::AccountEnd);
    }

    /// Has fields put on an item of what is shown of the agent's turn: the explanation of
    /// a tool's use on its row. Does not wait.
    pub fn explained(&self, item: String, fields: Value) {
        self.send_if_running(Ask::Explained { item, fields });
    }

    /// The fleet is a serial worker. Wait for the principal's mailbox reply before
    /// releasing any reservation. The actor never asks the fleet to handle this command.
    pub(crate) fn delegation(
        &self,
        command: DelegationCommand,
    ) -> Result<DelegationState, Unavailable> {
        self.delegation_reply(command)?
    }
    /// A mailbox timeout is distinct from a refusal returned by the actor.
    /// Do not undo a START that might still be executing.
    pub(crate) fn delegation_reply(
        &self,
        command: DelegationCommand,
    ) -> Result<Result<DelegationState, Unavailable>, Unavailable> {
        // Three seconds allows a durable append while bounding how long this
        // single fleet worker can delay unrelated requests per mailbox ask.
        self.enqueue_delegation(command)?
            .recv_timeout(Duration::from_secs(3))
            .map_err(|e| Unavailable::new(format!("delegation mailbox unavailable: {e}")))
    }
    pub(crate) fn enqueue_delegation(
        &self,
        command: DelegationCommand,
    ) -> Result<mpsc::Receiver<Result<DelegationState, Unavailable>>, Unavailable> {
        let (answer, reply) = mpsc::channel();
        self.enqueue(Ask::Delegation { command, answer })?;
        Ok(reply)
    }

    /// Ends the agent's thread, waiting for it no longer than `within`. Its turn, if one runs,
    /// is not touched. Every attempt waits on the same reply, including after a timeout.
    pub fn close(&self, within: Duration) -> bool {
        let mut state = self.close.lock();
        if matches!(*state, Closing::Open | Closing::Preparing) {
            let running = {
                let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Running(tx) => Some(tx.clone()),
                    ChannelState::Dormant(_) | ChannelState::Closed => {
                        *slot = ChannelState::Closed;
                        None
                    }
                }
            };
            let Some(tx) = running else {
                *state = Closing::Closed;
                self.close.changed.notify_all();
                return true;
            };
            *state = Closing::Requested;
            // A failed send drops the reply and takes the lock to mark the thread closed.
            drop(state);
            let _ = tx.send(Ask::Close(CloseReply(self.close.clone())));
            state = self.close.lock();
        }
        let (state, _) = self
            .close
            .changed
            .wait_timeout_while(state, within, |state| *state == Closing::Requested)
            .unwrap_or_else(PoisonError::into_inner);
        *state == Closing::Closed
    }
}
