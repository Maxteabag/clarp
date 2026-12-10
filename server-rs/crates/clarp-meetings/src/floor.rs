//! Pure turn and floor control state machine for multi-agent meetings.

use serde::{Deserialize, Serialize};

use crate::roster::{
    MAX_PARTICIPANTS, MeetingContact, Participant, ParticipantState, RosterError,
};

/// Lifecycle state of a meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingState {
    Live,
    Ended,
}

/// Reason a meeting ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingEndReason {
    Ended,
    Empty,
    Superseded,
    Stale,
}

impl MeetingEndReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ended => "ended",
            Self::Empty => "empty",
            Self::Superseded => "superseded",
            Self::Stale => "stale",
        }
    }
}

/// Supported floor and membership mutations on a live meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FloorAction {
    Add,
    Remove,
    Hold,
    Resume,
    Switch,
    Transfer,
    End,
    RouteSpeech,
}

impl FloorAction {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "add" => Some(Self::Add),
            "remove" => Some(Self::Remove),
            "hold" => Some(Self::Hold),
            "resume" => Some(Self::Resume),
            "switch" => Some(Self::Switch),
            "transfer" => Some(Self::Transfer),
            "end" => Some(Self::End),
            "route_speech" => Some(Self::RouteSpeech),
            _ => None,
        }
    }
}

/// Refusal produced by an invalid floor or meeting state transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FloorError {
    NotLive,
    NotInMeeting,
    ParticipantOnHold,
    Roster(RosterError),
}

impl FloorError {
    pub const fn status(&self) -> u16 {
        match self {
            Self::NotLive | Self::NotInMeeting | Self::ParticipantOnHold => 409,
            Self::Roster(err) => err.status(),
        }
    }
}

/// Deterministic summary returned by every meeting floor mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloorTransition {
    pub changed: bool,
    pub meeting_ended: bool,
    pub previous_floor: Option<String>,
    pub current_floor: Option<String>,
    pub revision: u64,
}

/// A multi-agent meeting with strict floor ownership and monotonic revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meeting {
    pub meeting_id: String,
    pub host_id: String,
    pub principal: String,
    pub topic: String,
    pub state: MeetingState,
    pub reason: Option<MeetingEndReason>,
    pub revision: u64,
    pub floor_session: Option<String>,
    pub participants: Vec<Participant>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub ended_at_ms: Option<i64>,
}

impl Meeting {
    /// Starts a live meeting with 1..=[`MAX_PARTICIPANTS`] deduplicated contacts.
    /// The first participant enters `Active` and takes the floor; remaining participants
    /// enter `Invited`.
    pub fn start(
        meeting_id: String,
        host_id: String,
        principal: String,
        topic: String,
        contacts: &[MeetingContact],
        now_ms: i64,
    ) -> Result<Self, FloorError> {
        let mut unique: Vec<&MeetingContact> = Vec::new();
        for contact in contacts {
            if !unique.iter().any(|seen| seen.session == contact.session) {
                unique.push(contact);
            }
        }
        if unique.is_empty() {
            return Err(FloorError::Roster(RosterError::EmptyRoster));
        }
        if unique.len() > MAX_PARTICIPANTS {
            return Err(FloorError::Roster(RosterError::TooManyParticipants {
                max: MAX_PARTICIPANTS,
            }));
        }
        let participants: Vec<Participant> = unique
            .into_iter()
            .enumerate()
            .map(|(idx, contact)| {
                let state = if idx == 0 {
                    ParticipantState::Active
                } else {
                    ParticipantState::Invited
                };
                Participant::from_contact(contact, state, now_ms)
            })
            .collect();
        let floor_session = participants.first().map(|p| p.session.clone());
        Ok(Self {
            meeting_id,
            host_id,
            principal,
            topic,
            state: MeetingState::Live,
            reason: None,
            revision: 1,
            floor_session,
            participants,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            ended_at_ms: None,
        })
    }

    pub const fn is_live(&self) -> bool {
        matches!(self.state, MeetingState::Live)
    }

    /// Number of participants currently in the meeting (excluding `Left`).
    pub fn present_count(&self) -> usize {
        self.participants
            .iter()
            .filter(|p| p.state.is_present())
            .count()
    }

    /// Sessions that can currently receive speech and hold the floor.
    pub fn reachable_sessions(&self) -> Vec<&str> {
        self.participants
            .iter()
            .filter(|p| p.state.is_reachable())
            .map(|p| p.session.as_str())
            .collect()
    }

    /// True when the meeting has exceeded `stale_ms` since its last activity.
    pub const fn is_stale(&self, now_ms: i64, stale_ms: i64) -> bool {
        self.is_live() && now_ms.saturating_sub(self.updated_at_ms) >= stale_ms
    }

    /// Adds a contact to the meeting (or re-invites one who previously left).
    pub fn add(
        &mut self,
        contact: &MeetingContact,
        now_ms: i64,
    ) -> Result<FloorTransition, FloorError> {
        self.require_live()?;
        let previous_floor = self.floor_session.clone();
        let present = self.present_count();
        if let Some(existing) = self
            .participants
            .iter_mut()
            .find(|p| p.session == contact.session)
        {
            if existing.state.is_present() {
                return Ok(self.unchanged(previous_floor));
            }
            if present >= MAX_PARTICIPANTS {
                return Err(FloorError::Roster(RosterError::TooManyParticipants {
                    max: MAX_PARTICIPANTS,
                }));
            }
            existing.set_state(ParticipantState::Invited, now_ms);
            if self.floor_session.is_none() {
                existing.set_state(ParticipantState::Active, now_ms);
                self.floor_session = Some(contact.session.clone());
            }
            return Ok(self.commit_change(previous_floor, now_ms));
        }
        if present >= MAX_PARTICIPANTS {
            return Err(FloorError::Roster(RosterError::TooManyParticipants {
                max: MAX_PARTICIPANTS,
            }));
        }
        let state = if self.floor_session.is_none() {
            ParticipantState::Active
        } else {
            ParticipantState::Invited
        };
        if self.floor_session.is_none() {
            self.floor_session = Some(contact.session.clone());
        }
        self.participants
            .push(Participant::from_contact(contact, state, now_ms));
        Ok(self.commit_change(previous_floor, now_ms))
    }

    /// Removes a participant. Passes floor to the next reachable participant or ends the
    /// meeting as `Empty` if no present participants remain.
    pub fn remove(&mut self, session: &str, now_ms: i64) -> Result<FloorTransition, FloorError> {
        self.require_live()?;
        let previous_floor = self.floor_session.clone();
        let Some(participant) = self
            .participants
            .iter_mut()
            .find(|p| p.session == session && p.state.is_present())
        else {
            return Err(FloorError::NotInMeeting);
        };
        participant.set_state(ParticipantState::Left, now_ms);
        if self.floor_session.as_deref() == Some(session) {
            self.reassign_floor(now_ms);
        }
        if self.present_count() == 0 {
            self.finish(MeetingEndReason::Empty, now_ms);
            return Ok(FloorTransition {
                changed: true,
                meeting_ended: true,
                previous_floor,
                current_floor: None,
                revision: self.revision,
            });
        }
        Ok(self.commit_change(previous_floor, now_ms))
    }

    /// Puts a participant on hold, reassigning the floor if they currently held it.
    pub fn hold(&mut self, session: &str, now_ms: i64) -> Result<FloorTransition, FloorError> {
        self.require_live()?;
        let previous_floor = self.floor_session.clone();
        let Some(participant) = self
            .participants
            .iter_mut()
            .find(|p| p.session == session && p.state.is_present())
        else {
            return Err(FloorError::NotInMeeting);
        };
        if !participant.set_state(ParticipantState::OnHold, now_ms) {
            return Ok(self.unchanged(previous_floor));
        }
        if self.floor_session.as_deref() == Some(session) {
            self.reassign_floor(now_ms);
        }
        Ok(self.commit_change(previous_floor, now_ms))
    }

    /// Resumes an on-hold participant, granting them the floor if nobody currently holds it.
    pub fn resume(&mut self, session: &str, now_ms: i64) -> Result<FloorTransition, FloorError> {
        self.require_live()?;
        let previous_floor = self.floor_session.clone();
        let Some(participant) = self
            .participants
            .iter_mut()
            .find(|p| p.session == session && p.state.is_present())
        else {
            return Err(FloorError::NotInMeeting);
        };
        let next_state = if self.floor_session.is_none() {
            ParticipantState::Active
        } else {
            ParticipantState::Invited
        };
        let changed = participant.set_state(next_state, now_ms);
        if self.floor_session.is_none() {
            self.floor_session = Some(session.to_string());
            return Ok(self.commit_change(previous_floor, now_ms));
        }
        if !changed {
            return Ok(self.unchanged(previous_floor));
        }
        Ok(self.commit_change(previous_floor, now_ms))
    }

    /// Moves the floor to an existing participant (resuming them if on hold).
    pub fn switch_floor(
        &mut self,
        session: &str,
        now_ms: i64,
    ) -> Result<FloorTransition, FloorError> {
        self.require_live()?;
        let previous_floor = self.floor_session.clone();
        let Some(participant) = self
            .participants
            .iter_mut()
            .find(|p| p.session == session && p.state.is_present())
        else {
            return Err(FloorError::NotInMeeting);
        };
        let state_changed = participant.set_state(ParticipantState::Active, now_ms);
        let floor_changed = self.floor_session.as_deref() != Some(session);
        self.floor_session = Some(session.to_string());
        if !state_changed && !floor_changed {
            return Ok(self.unchanged(previous_floor));
        }
        Ok(self.commit_change(previous_floor, now_ms))
    }

    /// Transfers the floor to `target`, adding them if absent and marking the prior floor
    /// holder as `Left` when different.
    pub fn transfer(
        &mut self,
        target: &MeetingContact,
        now_ms: i64,
    ) -> Result<FloorTransition, FloorError> {
        self.require_live()?;
        let previous_floor = self.floor_session.clone();
        if let Some(prev) = previous_floor.as_deref()
            && prev != target.session
            && let Some(holder) = self.participants.iter_mut().find(|p| p.session == prev)
        {
            holder.set_state(ParticipantState::Left, now_ms);
        }
        if let Some(existing) = self
            .participants
            .iter_mut()
            .find(|p| p.session == target.session)
        {
            existing.set_state(ParticipantState::Active, now_ms);
        } else {
            if self.present_count() >= MAX_PARTICIPANTS {
                return Err(FloorError::Roster(RosterError::TooManyParticipants {
                    max: MAX_PARTICIPANTS,
                }));
            }
            self.participants.push(Participant::from_contact(
                target,
                ParticipantState::Active,
                now_ms,
            ));
        }
        self.floor_session = Some(target.session.clone());
        Ok(self.commit_change(previous_floor, now_ms))
    }

    /// Routes spoken turn to a reachable participant, refusing if the target is on hold.
    pub fn route_speech(
        &mut self,
        session: &str,
        now_ms: i64,
    ) -> Result<FloorTransition, FloorError> {
        self.require_live()?;
        let previous_floor = self.floor_session.clone();
        let Some(participant) = self
            .participants
            .iter_mut()
            .find(|p| p.session == session && p.state.is_present())
        else {
            return Err(FloorError::NotInMeeting);
        };
        if participant.state == ParticipantState::OnHold {
            return Err(FloorError::ParticipantOnHold);
        }
        let state_changed = participant.set_state(ParticipantState::Active, now_ms);
        let floor_changed = self.floor_session.as_deref() != Some(session);
        self.floor_session = Some(session.to_string());
        if !state_changed && !floor_changed {
            return Ok(self.unchanged(previous_floor));
        }
        Ok(self.commit_change(previous_floor, now_ms))
    }

    /// Ends the meeting with `reason`.
    pub fn end(&mut self, reason: MeetingEndReason, now_ms: i64) -> FloorTransition {
        let previous_floor = self.floor_session.clone();
        if !self.is_live() {
            return self.unchanged(previous_floor);
        }
        self.finish(reason, now_ms);
        FloorTransition {
            changed: true,
            meeting_ended: true,
            previous_floor,
            current_floor: None,
            revision: self.revision,
        }
    }

    fn require_live(&self) -> Result<(), FloorError> {
        self.is_live().then_some(()).ok_or(FloorError::NotLive)
    }

    fn reassign_floor(&mut self, now_ms: i64) {
        self.floor_session = None;
        if let Some(next) = self
            .participants
            .iter_mut()
            .find(|p| p.state.is_reachable())
        {
            next.set_state(ParticipantState::Active, now_ms);
            self.floor_session = Some(next.session.clone());
        }
    }

    fn finish(&mut self, reason: MeetingEndReason, now_ms: i64) {
        self.state = MeetingState::Ended;
        self.reason = Some(reason);
        self.floor_session = None;
        self.revision = self.revision.saturating_add(1);
        self.updated_at_ms = now_ms;
        self.ended_at_ms = Some(now_ms);
    }

    fn commit_change(&mut self, previous_floor: Option<String>, now_ms: i64) -> FloorTransition {
        self.revision = self.revision.saturating_add(1);
        self.updated_at_ms = now_ms;
        FloorTransition {
            changed: true,
            meeting_ended: false,
            previous_floor,
            current_floor: self.floor_session.clone(),
            revision: self.revision,
        }
    }

    fn unchanged(&self, previous_floor: Option<String>) -> FloorTransition {
        FloorTransition {
            changed: false,
            meeting_ended: false,
            previous_floor,
            current_floor: self.floor_session.clone(),
            revision: self.revision,
        }
    }
}
