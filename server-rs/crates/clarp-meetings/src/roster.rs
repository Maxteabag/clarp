//! Meeting and group-call roster types and contact resolution rules.

use serde::{Deserialize, Serialize};

/// Maximum number of non-left participants allowed in a single meeting or group call.
pub const MAX_PARTICIPANTS: usize = 8;

/// Minimum normalized character count for prefix matching a spoken participant name.
pub const PREFIX_MATCH_MIN_CHARS: usize = 3;

/// Lifecycle state of a single participant in a meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantState {
    Invited,
    Active,
    OnHold,
    Left,
}

impl ParticipantState {
    /// Whether the participant can receive speech and hold the floor.
    pub const fn is_reachable(self) -> bool {
        matches!(self, Self::Invited | Self::Active)
    }

    /// Whether the participant still occupies a seat in the meeting.
    pub const fn is_present(self) -> bool {
        !matches!(self, Self::Left)
    }

    /// Canonical wire string for this state.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invited => "invited",
            Self::Active => "active",
            Self::OnHold => "on_hold",
            Self::Left => "left",
        }
    }

    /// Parses a wire string into a [`ParticipantState`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "invited" => Some(Self::Invited),
            "active" => Some(Self::Active),
            "on_hold" => Some(Self::OnHold),
            "left" => Some(Self::Left),
            _ => None,
        }
    }
}

/// An agent eligible to join a meeting roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingContact {
    pub session: String,
    pub agent_id: String,
    pub persona: String,
    pub helper: bool,
}

/// Minimal disambiguation summary returned when a name matches multiple contacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactBrief {
    pub session: String,
    pub persona: String,
}

impl From<&MeetingContact> for ContactBrief {
    fn from(contact: &MeetingContact) -> Self {
        Self {
            session: contact.session.clone(),
            persona: contact.persona.clone(),
        }
    }
}

/// One participant entry inside an active or archived meeting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Participant {
    pub session: String,
    pub agent_id: String,
    pub persona: String,
    pub state: ParticipantState,
    pub joined_at_ms: i64,
    pub changed_at_ms: i64,
}

impl Participant {
    pub fn from_contact(contact: &MeetingContact, state: ParticipantState, now_ms: i64) -> Self {
        Self {
            session: contact.session.clone(),
            agent_id: contact.agent_id.clone(),
            persona: contact.persona.clone(),
            state,
            joined_at_ms: now_ms,
            changed_at_ms: now_ms,
        }
    }

    /// Transitions the participant's state, updating `changed_at_ms` only on actual change.
    pub fn set_state(&mut self, next: ParticipantState, now_ms: i64) -> bool {
        if self.state == next {
            return false;
        }
        self.state = next;
        self.changed_at_ms = now_ms;
        true
    }
}

/// Refusal reasons during roster resolution or membership checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterError {
    UnknownAgent,
    AmbiguousAgent(Vec<ContactBrief>),
    EmptyRoster,
    TooManyParticipants { max: usize },
}

impl RosterError {
    pub const fn status(&self) -> u16 {
        match self {
            Self::UnknownAgent => 404,
            Self::AmbiguousAgent(_) => 409,
            Self::EmptyRoster | Self::TooManyParticipants { .. } => 400,
        }
    }

    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnknownAgent => "unknown agent",
            Self::AmbiguousAgent(_) => "ambiguous agent",
            Self::EmptyRoster => "at least one agent is required",
            Self::TooManyParticipants { .. } => "too many participants",
        }
    }
}

/// Lowercased alphanumeric characters of a contact name or session.
pub fn normalize_letters(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

/// Spoken stem of a session slug (strips a trailing `-<alnum<=8>` suffix when present).
pub fn session_stem(session: &str) -> String {
    match session.rsplit_once('-') {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail.chars().all(char::is_alphanumeric)
                && tail.chars().count() <= 8 =>
        {
            normalize_letters(head)
        }
        _ => normalize_letters(session),
    }
}

fn match_score(spoken: &str, contact: &MeetingContact) -> u8 {
    let mut best = 0u8;
    for candidate in [
        normalize_letters(&contact.persona),
        session_stem(&contact.session),
    ] {
        if candidate.is_empty() {
            continue;
        }
        if spoken == candidate {
            return 3;
        }
        let prefix = candidate.starts_with(spoken) || spoken.starts_with(&candidate);
        if spoken.chars().count() >= PREFIX_MATCH_MIN_CHARS && prefix {
            best = best.max(2);
        }
    }
    best
}

/// Resolves a typed or spoken agent reference against `roster`.
///
/// Exact session matches work for any contact (including helpers). Persona and spoken
/// stem matches skip helper agents and break ties in favor of a contact already in
/// `in_meeting`.
pub fn resolve_contact<'a>(
    name: &str,
    roster: &'a [MeetingContact],
    in_meeting: &[&str],
) -> Result<&'a MeetingContact, RosterError> {
    let wanted = name.trim();
    let lower = wanted.to_lowercase();
    if let Some(found) = roster
        .iter()
        .find(|contact| contact.session.to_lowercase() == lower)
    {
        return Ok(found);
    }
    if !wanted.is_empty() {
        let by_persona: Vec<&MeetingContact> = roster
            .iter()
            .filter(|contact| !contact.helper && contact.persona.to_lowercase() == lower)
            .collect();
        match by_persona.as_slice() {
            [one] => return Ok(one),
            [_, _, ..] => {
                let inside: Vec<&MeetingContact> = by_persona
                    .iter()
                    .copied()
                    .filter(|contact| in_meeting.contains(&contact.session.as_str()))
                    .collect();
                if let [one] = inside.as_slice() {
                    return Ok(one);
                }
                return Err(RosterError::AmbiguousAgent(
                    by_persona.into_iter().map(ContactBrief::from).collect(),
                ));
            }
            [] => {}
        }
    }
    let spoken = normalize_letters(wanted);
    if spoken.is_empty() {
        return Err(RosterError::UnknownAgent);
    }
    let scored: Vec<(u8, &MeetingContact)> = roster
        .iter()
        .filter(|contact| !contact.helper)
        .map(|contact| (match_score(&spoken, contact), contact))
        .collect();
    let top = scored.iter().map(|(score, _)| *score).max().unwrap_or(0);
    let mut found: Vec<&MeetingContact> = scored
        .iter()
        .filter(|(score, _)| *score == top && *score > 0)
        .map(|(_, contact)| *contact)
        .collect();
    if found.len() > 1 {
        let inside: Vec<&MeetingContact> = found
            .iter()
            .copied()
            .filter(|contact| in_meeting.contains(&contact.session.as_str()))
            .collect();
        if inside.len() == 1 {
            found = inside;
        }
    }
    match found.as_slice() {
        [] => Err(RosterError::UnknownAgent),
        [one] => Ok(one),
        many => Err(RosterError::AmbiguousAgent(
            many.iter().copied().map(ContactBrief::from).collect(),
        )),
    }
}
