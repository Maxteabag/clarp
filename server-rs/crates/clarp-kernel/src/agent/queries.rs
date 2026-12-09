//! Read-only state queries and mailbox/steering/takeover predicates on [`Agent`].

use std::collections::BTreeMap;

use crate::compaction::LastCompaction;
use crate::control::Control;
use crate::steering::{FollowUp, Gathered, Join, Stage};
use crate::turn::{Admission, COMPACTION, Origin, Parked, Queued, Settled, Turn, TurnId};

use super::types::joins_live;
use super::{Agent, Note, Refusal, Rest, TRANSIT_CHECKPOINT, ToolSelection, TransitCheckpoint};

impl Agent {
    pub fn live(&self) -> Option<&Turn> {
        self.live.as_ref()
    }

    pub fn joins(&self) -> &BTreeMap<TurnId, FollowUp> {
        &self.joins
    }

    /// Message sequences of follow-ups read into earlier parked attempts of the live turn.
    pub fn carried_joins(&self) -> &[u64] {
        &self.carried_joins
    }

    /// The user's messages this turn took into its own prompt, in order: none for a turn that
    /// took none, or that has ended.
    pub fn gathered(&self, turn: TurnId) -> &[Gathered] {
        self.gathered.get(&turn).map_or(&[], Vec::as_slice)
    }

    /// Whether a waiting message would go to the tool together with the user's messages
    /// beside it, once its turn comes: the user's own words, said to the agent (not left for
    /// later, and not another agent's), given to no tool before, held by no Stop, and not
    /// reserved for a process that runs. Whether one is the words of another agent the
    /// kernel does not know; the actor asks the log.
    pub fn goes_together(&self, queued: &Queued) -> bool {
        queued.admission == Admission::Queue
            && queued.origin.is_user_send()
            && queued.attempt <= 1
            && !self.holds(queued.id)
            && !self.joins.contains_key(&queued.id)
    }

    /// The waiting messages that go to the tool with the message of the turn that is being
    /// started, as [`Command::Join`] with [`Join::together`] takes them: those directly
    /// behind it in the mailbox, in order, newer than it, while each [`goes_together`]. The
    /// first that does not ends the run, and it and all after it keep their own turns.
    ///
    /// [`goes_together`]: Self::goes_together
    pub fn waiting_together(&self) -> Vec<TurnId> {
        let Some(Turn::Starting(starting)) = &self.live else {
            return Vec::new();
        };
        if starting.attempt > 1 || starting.ran_before || !starting.origin.is_user_send() {
            return Vec::new();
        }
        let mut newest = self
            .gathered(starting.id)
            .last()
            .map_or(starting.id, |last| last.turn);
        self.mailbox
            .iter()
            .take_while(|queued| {
                let next = queued.id > newest && self.goes_together(queued);
                newest = queued.id;
                next
            })
            .map(|queued| queued.id)
            .collect()
    }

    /// The position in the log of the event applied next.
    pub fn at(&mut self, position: u64) {
        self.at = position;
    }

    /// How many times the user stopped the agent.
    pub fn user_stop_generation(&self) -> u64 {
        self.user_stop_generation
    }

    /// The user sends whose delivery can still change.
    pub fn deliveries(&self) -> &crate::delivery::Ledger {
        &self.deliveries
    }

    /// The same, to take what changed or to fold the log quietly.
    pub fn deliveries_mut(&mut self) -> &mut crate::delivery::Ledger {
        &mut self.deliveries
    }

    pub fn waiting(&self) -> impl Iterator<Item = &Queued> {
        self.mailbox.iter()
    }

    pub fn import_held(&self) -> bool {
        self.import_held
    }

    pub fn is_paused(&self) -> bool {
        self.paused || self.moved.is_some()
    }

    pub fn moved(&self) -> Option<&crate::agent_moves::Mark> {
        self.moved.as_ref()
    }

    pub fn require_here(&self) -> Result<(), Refusal> {
        match self.moved() {
            Some(mark) => Err(Refusal::Moved(mark.clone())),
            None => Ok(()),
        }
    }

    pub(super) fn unsent(&self, turn: TurnId) -> Option<Queued> {
        match self.live.as_ref()? {
            Turn::Starting(starting) if starting.id == turn && !starting.ran_before => {
                Some(Queued {
                    id: turn,
                    message_seq: starting.message_seq,
                    origin: starting.origin.clone(),
                    accepted_at_ms: starting.accepted_at_ms,
                    admission: Admission::Queue,
                    user_word: false,
                    attempt: starting.attempt.saturating_add(1),
                    given_back: 0,
                })
            }
            Turn::Parked(parked) if parked.id == turn && !parked.ran => Some(Queued {
                id: turn,
                message_seq: parked.message_seq,
                origin: parked.origin.clone(),
                accepted_at_ms: parked.accepted_at_ms,
                admission: Admission::Queue,
                user_word: false,
                attempt: parked.attempts.saturating_add(1),
                given_back: 0,
            }),
            _ => None,
        }
    }

    /// Maximum committed turn start, rebuilt by the same event fold on open.
    pub fn latest_turn_start(&self) -> i64 {
        self.latest_turn_start.unwrap_or(0)
    }

    /// Newest committed start or state change of a turn, including after replay.
    pub fn latest_turn_activity(&self) -> Option<i64> {
        self.latest_turn_activity
    }

    pub(super) fn note_turn_activity(&mut self, at_ms: i64) {
        self.latest_turn_activity = Some(
            self.latest_turn_activity
                .map_or(at_ms, |old| old.max(at_ms)),
        );
    }

    /// How many turns have ended, however they ended.
    pub fn settled(&self) -> u64 {
        self.settled
    }

    /// How often the queue has changed: a message had to wait, a waiting one started or was
    /// taken back, the mailbox was held or let go.
    pub fn stop_generation(&self) -> u64 {
        self.stop_generation
    }

    pub fn queue_revision(&self) -> u64 {
        self.queue_revision
    }

    pub(crate) fn queue_item_shown(&mut self) {
        self.queue_revision += 1;
    }

    /// Whether the live turn came through the queue: it had to wait, or it was left for later.
    pub fn live_from_queue(&self) -> bool {
        self.live.is_some() && self.live_from_queue
    }

    /// The failure count while a queued turn has yet to reach its tool (R193).
    pub fn handoff_launch_failures(&self) -> Option<u32> {
        let never_ran = match self.live.as_ref()? {
            Turn::Starting(turn) => !turn.ran_before,
            Turn::Parked(turn) => !turn.ran,
            _ => false,
        };
        (self.live_from_queue && never_ran).then_some(self.handoff_launch_failures)
    }

    pub fn live_takeover(&self) -> Option<&crate::takeover::Start> {
        self.live_takeover.as_ref()
    }

    /// A fresh first turn can be replaced without discarding any prior provider history.
    pub fn fresh_first_turn(&self) -> bool {
        self.live_id() == Some(TurnId(1))
            && self.settled == 0
            && !self.arrived
            && !self.live_resumed_session
    }

    pub fn selected_takeover(&self) -> Option<&crate::takeover::Selection> {
        self.selected_takeover.as_ref()
    }

    /// The next turn must be the new user message. Preparation and commitment both use this
    /// rule so a Stop or a different queue head does not silently lose accepted work.
    pub fn can_take_over(&self, from: TurnId, into: TurnId, attempt: u32) -> bool {
        let (live, origin, live_attempt) = match &self.live {
            Some(Turn::Starting(turn)) => (turn.id, &turn.origin, turn.attempt),
            Some(Turn::Running(turn)) => (turn.id, &turn.origin, turn.attempt),
            _ => return false,
        };
        live == from
            && live_attempt == attempt
            && origin.is_user()
            && self.stopping.is_none()
            && self.live_takeover.is_none()
            && self.joins.is_empty()
            // What a turn took into its prompt is in no takeover's input: a turn of a later
            // attempt, whose joins are gone, keeps it all the same.
            && self.gathered(live).is_empty()
            && !self.paused
            && self.next_to_run().is_some_and(|next| {
                next.id == into && next.origin.is_user() && next.admission == Admission::Queue
            })
    }

    /// The last turn that held the agent and ended. A message that was taken back never did.
    pub fn last(&self) -> Option<&Settled> {
        self.last.as_ref()
    }

    /// The last turn carried the user's word: a front desk's relay of it, or the user's own
    /// message given back. Such a turn is the user's, whoever sent it.
    pub fn last_carried_user_word(&self) -> bool {
        self.last.is_some() && self.last_user_word
    }

    /// The first interrupted state since a completed or waiting turn.
    pub fn interrupted_since_ms(&self) -> Option<i64> {
        self.interrupted_since_ms
    }

    /// The user's compaction whose turn ended, also one taken back before it began, while what
    /// it did is not said yet.
    pub fn compaction_owed(&self) -> Option<&Settled> {
        self.compaction_owed.as_ref()
    }

    /// What the user's last compaction did. None until the agent's first.
    pub fn last_compaction(&self) -> Option<&LastCompaction> {
        self.last_compaction.as_ref()
    }

    /// The tool's own session, where the agent's next turn continues.
    pub fn backend_session(&self) -> Option<&str> {
        self.backend_session.as_deref()
    }

    /// The tool the agent changed from, while its new tool has no session of its conversation
    /// yet: its next turn begins one that opens with the Host's record of it.
    pub fn carried_from(&self) -> Option<&str> {
        self.carried_from.as_deref()
    }

    /// What that turn opens with, where the change said: the record of the conversation as
    /// it was carried, made when the agent moved.
    pub fn carried_opening(&self) -> Option<&str> {
        self.carried_from
            .as_ref()
            .and(self.carried_opening.as_deref())
    }

    /// The tools the agent's log last changed it from and to, since it was last started
    /// again.
    pub fn changed(&self) -> Option<(&str, &str)> {
        self.changed
            .as_ref()
            .map(|(from, to, _)| (from.as_str(), to.as_str()))
    }

    /// A provider-capacity wait has no running process to interrupt.
    pub fn expected_transit_checkpoint(&self) -> Option<TransitCheckpoint> {
        self.transit_checkpoint
    }

    pub fn checkpointed_for_transit(&self) -> bool {
        matches!(self.live, Some(Turn::Parked(ref wait)) if wait.kind == TRANSIT_CHECKPOINT)
    }

    pub fn parked_for_transit(&self) -> Option<&Parked> {
        match self.live.as_ref() {
            Some(Turn::Parked(waiting))
                if (waiting.wait.is_for_an_account() || waiting.kind == TRANSIT_CHECKPOINT)
                    && waiting.origin != Origin::NativeGoal =>
            {
                Some(waiting)
            }
            _ => None,
        }
    }

    /// Pending resume after a committed switch. A later wait on the target is a new wait.
    pub fn transit_resume(&self) -> Option<TurnId> {
        let next = self.transit_attempt.as_ref()?;
        let waiting = self.parked_for_transit()?;
        (next.turn == waiting.id && next.attempt == waiting.attempts.saturating_add(1))
            .then_some(next.turn)
    }

    pub fn resumed_by_transit(&self, turn: TurnId, attempt: u32) -> bool {
        self.transit_attempt
            .as_ref()
            .is_some_and(|next| next.turn == turn && next.attempt == attempt)
    }

    pub fn changed_selection(&self) -> Option<&ToolSelection> {
        self.changed
            .as_ref()
            .and_then(|(_, _, selection)| selection.as_ref())
    }

    /// When the agent's log last changed its tool, since it was last started again.
    pub fn changed_at_ms(&self) -> Option<i64> {
        self.changed_at_ms
    }

    /// Whether a live tool ever named a session that this agent could not bind.
    pub fn refused_live_binding(&self) -> bool {
        self.refused_live_binding
    }

    // Old events remain readable. A refused binding leaves the next launch fresh.
    pub(super) fn bind_session(&mut self, name: Option<&str>) {
        self.backend_session = name
            .filter(|id| crate::native_session_name(id))
            .map(str::to_owned);
    }

    /// Whether the agent came from another Host, where it had worked. One that has run no
    /// turn here is then at rest, and not new.
    pub fn arrived(&self) -> bool {
        self.arrived
    }

    /// What the agent says it is busy with beyond its turns. Empty: nothing.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// When the agent set the label it has, while it has one.
    pub fn label_at(&self) -> Option<i64> {
        self.label_at
    }

    /// What the agent rests in since it last said so. `None` once a turn has started since.
    pub fn resting(&self) -> Option<Rest> {
        self.resting
    }

    /// The number the next accepted message's turn will have.
    pub fn next_turn(&self) -> TurnId {
        TurnId(self.next_turn)
    }

    /// Who asked the live turn to stop, while it has not gone yet.
    pub fn stopping(&self) -> Option<&Control> {
        self.stopping.as_ref()
    }

    /// Whether a message from `origin`, said to the agent now, takes the live turn's place at
    /// once rather than wait behind it (issue 839): a person's message (the user's, or the
    /// Oracle's on the user's behalf) never waits behind a turn that is not a person's:
    /// another agent's message, a trigger, a goal's wake, a janitor. The user's own turn, one
    /// that carries the user's word (a front desk's relay), a Codex native goal's turn, and the
    /// tool's compaction or summary for a move are not made to give way, and neither is a turn already on its way
    /// out: the message waits for those, or is read into them, as before.
    pub fn owner_goes_first(&self, origin: &Origin) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        let housekeeping = matches!(live.origin(), Origin::Trigger { name }
            if name == COMPACTION || name == crate::turn::TRANSIT_SUMMARY);
        // A Codex native goal's turn is the owner's own goal at work, and cutting it pauses
        // that goal: the owner's message waits for it, as for his own turn.
        let native_goal = matches!(live.origin(), Origin::NativeGoal);
        origin.is_user_send()
            && self.stopping.is_none()
            && self.moved.is_none()
            && !self.import_held
            && !self.live_user_word
            && !live.origin().is_user_send()
            && !housekeeping
            && !native_goal
    }

    /// Whether the live turn may be cut for a message of the owner's that takes it over: not a
    /// Codex native goal's own turn, nor the tool's compaction or summary for a move. No live
    /// turn is cuttable too: there is nothing to cut.
    pub fn live_cuttable(&self) -> bool {
        !self.live.as_ref().is_some_and(|live| {
            matches!(live.origin(), Origin::NativeGoal)
                || matches!(live.origin(), Origin::Trigger { name }
                    if name == COMPACTION || name == crate::turn::TRANSIT_SUMMARY)
        })
    }

    /// The Stop request's journaled time, while the turn's process is still being retired.
    pub fn stopping_since_ms(&self) -> Option<i64> {
        self.stopping_since_ms
    }

    /// The note a repair left, while nothing about the agent's state changed since.
    pub fn note(&self) -> Option<&Note> {
        self.note.as_ref()
    }

    pub(super) fn live_id(&self) -> Option<TurnId> {
        self.live.as_ref().map(Turn::id)
    }

    /// The waiting turn that runs when the agent is free: the first one no hold holds.
    pub(super) fn next_to_run(&self) -> Option<&Queued> {
        if self.moved.is_some() {
            return None;
        }
        self.mailbox.iter().find(|queued| self.runnable(queued))
    }

    pub(super) fn has_owner_priority(&self, waiting: &Queued) -> bool {
        waiting.admission == Admission::Direct
            || waiting.user_word
            || waiting.origin.is_user_send()
            // An unsent relay returned by a move or Transit retains its verified word here.
            || self.held_user_word.contains(&waiting.id)
    }

    pub(super) fn runnable(&self, queued: &Queued) -> bool {
        !self.joins.contains_key(&queued.id)
            && (!self.paused
                || queued.admission == Admission::Direct
                || self.unheld.contains(&queued.id))
    }

    /// A fresh user message reaching the agent is a continuation after a user Stop.
    /// An older message selected by Send Now and automatic work do not release the hold.
    pub(super) fn continues_user_queue(&self, next: &Queued) -> bool {
        self.user_stop_floor.is_some_and(|floor| {
            next.id.0 >= floor
                && next.origin.is_user_send()
                && matches!(next.admission, Admission::Queue | Admission::Later)
        })
    }

    pub(super) fn can_join(&self, turn: TurnId, join: &Join) -> bool {
        self.moved.is_none()
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.id() == join.into && live.has_process())
            && self.stopping.is_none()
            && self.selected_takeover.is_none()
            && self
                .mailbox
                .iter()
                .any(|waiting| waiting.id == turn && joins_live(waiting))
            && !self.holds(turn)
            && (!join.together || self.can_gather(turn, join.into))
            && !join.uuid.is_empty()
            && !self.joins.contains_key(&turn)
            && !self.joins.values().any(|held| held.join.uuid == join.uuid)
    }

    /// How many waiting messages run before a message of the owner's said now (issue 918):
    /// the owner's earlier words, verified relays and take-overs that can run.
    pub fn ahead_of_owner(&self) -> usize {
        self.mailbox
            .iter()
            .filter(|waiting| {
                self.has_owner_priority(waiting)
                    && self.runnable(waiting)
                    && !(self.paused && self.import_held)
            })
            .count()
    }

    /// The user's words that wait and were said before `turn`, oldest first, and are not yet
    /// given to the live turn: a message of the user's steers into the live turn only once none
    /// of these waits (issue 839), so the tool reads the user's messages in the order they were
    /// said. They go in first, or the newer one waits with them.
    pub fn older_words_waiting(&self, turn: TurnId) -> Vec<TurnId> {
        let mut older: Vec<TurnId> = self
            .mailbox
            .iter()
            .filter(|waiting| {
                waiting.id < turn && joins_live(waiting) && !self.joins.contains_key(&waiting.id)
            })
            .map(|waiting| waiting.id)
            .collect();
        older.sort();
        older
    }

    /// Whether a message of the user's accepted now could be read into the live turn
    /// ([`Command::Join`]), as far as the agent's state says: a process runs it, nothing ends
    /// or moves it, no hold holds what waits, and none of the user's older words waits
    /// unread. The owner's message steers into a turn that is not his only then; else that
    /// turn makes way for it (issue 839).
    pub fn live_takes_words(&self) -> bool {
        self.live_takes_steers()
            && !self.paused
            && self.older_words_waiting(TurnId(self.next_turn)).is_empty()
    }

    /// Whether the live turn can be given a message of the user's on its input now, as far as
    /// the agent's state says: a process runs it, nothing ends or moves it, and no message a
    /// Stop let go waits to run before newer ones (issue 867, `steerable`). The user's older
    /// words that wait do not stop it: a steer reads them in first, oldest first.
    pub fn live_takes_steers(&self) -> bool {
        self.moved.is_none()
            && self.live.as_ref().is_some_and(Turn::has_process)
            && self.stopping.is_none()
            && self.selected_takeover.is_none()
            && !self.import_held
            && self.stop_released.is_empty()
    }

    /// A message goes into the prompt of the turn that is being started only as the next of
    /// [`Agent::waiting_together`], and only once the one before it was read: so the prompt
    /// holds the user's messages in the order they were said, and none twice.
    fn can_gather(&self, turn: TurnId, into: TurnId) -> bool {
        self.live_id() == Some(into)
            && !self
                .joins
                .values()
                .any(|held| held.join.together && held.stage == Stage::Pending)
            && self.waiting_together().first() == Some(&turn)
    }

    /// The user's messages a turn took into its prompt and never began to answer wait again,
    /// in the order they were said: behind a direct message, which runs before everything,
    /// and ahead of the rest. Their rows stay where they are, and a turn that takes one again
    /// writes no second row (the journal's `enter`). A Stop's hold holds them with the rest.
    pub(super) fn give_back(&mut self, gathered: Vec<Gathered>) {
        if gathered.is_empty() {
            return;
        }
        let at = self
            .mailbox
            .iter()
            .position(|waiting| waiting.admission != Admission::Direct)
            .unwrap_or(self.mailbox.len());
        for (offset, one) in gathered.into_iter().enumerate() {
            self.waited.insert(one.turn);
            self.mailbox.insert(
                at + offset,
                Queued {
                    id: one.turn,
                    message_seq: one.message_seq,
                    origin: one.origin,
                    admission: Admission::Queue,
                    accepted_at_ms: one.accepted_at_ms,
                    user_word: true,
                    attempt: 1,
                    given_back: one.given_back.saturating_add(1),
                },
            );
        }
        self.queue_revision += 1;
    }

    /// Whether a message admitted this way now would start at once, without waiting: and so
    /// whether it is in the conversation at once. One that must wait enters it in the write
    /// that starts its turn (D14).
    pub fn starts_at_once(&self, admission: Admission) -> bool {
        self.moved.is_none()
            && !self.import_held
            && self.live.is_none()
            && !(self.paused && admission == Admission::Background)
    }

    /// Whether a hold holds this waiting turn.
    pub fn holds(&self, turn: TurnId) -> bool {
        self.paused
            && self.mailbox.iter().any(|queued| {
                queued.id == turn
                    && (self.import_held
                        || (queued.admission != Admission::Direct && !self.unheld.contains(&turn)))
            })
    }
}
