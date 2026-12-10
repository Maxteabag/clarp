//! The lines an agent says aloud, and what became of each.
//!
//! What an agent marks for the ear in a reply is spoken: each marked part, in pieces an
//! engine takes, is a line. A line is written into the agent's log in the same breath as its
//! reply, so a line waits to be spoken exactly when its reply is in the conversation, and a
//! Host that is started again finds what it still owes the ear.
//!
//! A line goes one way: it waits, an engine speaks it into a clip, the clip is whole or the
//! engine failed. One line of an agent is spoken at a time, in the order they were said. A
//! line an engine had begun long before a restart is not begun again: whoever was listening
//! heard its beginning then, or was not listening any more (the Python Host's rule for its
//! queue of speech, `tts_queue_records.py` and `tts_worker.recover_in_flight`).

use std::sync::Arc;

use clarp_speech::markup::{speak_blocks, spoken_chunks_for_tts};
use serde::{Deserialize, Serialize};

/// The most signs of one line: what an engine takes of a text at once.
pub const MOST_SIGNS: usize = 1_800;

/// How long ago an engine may have begun a line for the line to be begun again after a
/// restart.
pub const BEGUN_AGAIN_WITHIN_MS: i64 = 2 * 60 * 1_000;

/// What is said of a line that was being spoken when its Host went away, too long ago.
pub const CUT_OFF: &str = "the Host was started again while this was being spoken";

/// How long a line may have waited when its Host is started again for it still to be
/// spoken. A Host that was away for longer says nothing of what was said before it went:
/// by then it is no news to the ear.
pub const WAITS_AT_MOST_MS: i64 = 30 * 60 * 1_000;

/// What is said of a line that waited for a Host that was away too long.
pub const WAITED_TOO_LONG: &str = "the Host was away for too long for this still to be spoken";

/// How long a line that is over is kept in mind, and its clip kept to be played again: the
/// Python Host's week of retained replies (`REPLAY_RETAIN_SEC`). The log keeps every line.
pub const KEPT_FOR_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

/// How long ago a clip may have been announced to be offered again to an app that did not
/// say it played it, and how many such clips are offered at once (`recoverable_events`).
pub const OFFERED_AGAIN_WITHIN_MS: i64 = 10 * 60 * 1_000;
pub const OFFERED_AGAIN_AT_MOST: usize = 3;
/// How many clips an app said it holds back are offered again.
pub const HELD_AT_MOST: usize = 64;

/// How a line stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineState {
    /// It waits to be spoken.
    #[default]
    Queued,
    /// An engine is speaking it: its clip is being made.
    Speaking,
    /// Its clip is whole.
    Spoken,
    /// No engine spoke it, or not all of it. `error` says why.
    Failed,
    /// It was taken back before it was spoken: its turn was stopped.
    Dropped,
}

impl LineState {
    /// Whether nothing more happens to a line that stands so.
    pub fn is_over(self) -> bool {
        matches!(self, Self::Spoken | Self::Failed | Self::Dropped)
    }
}

fn is_false(truth: &bool) -> bool {
    !*truth
}

/// A line an agent says aloud, as a change left it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Line {
    /// `s-`, the reply's id without its `r-`, and the line's place among the reply's lines.
    pub id: String,
    pub turn: u64,
    /// The reply it is a piece of.
    pub reply: String,
    /// What is said: the piece as the agent wrote it, as an engine is handed it.
    pub text: String,
    /// It begins a part of the reply that is for the ear. An agent the user is not looking
    /// at says who speaks there.
    #[serde(default, skip_serializing_if = "is_false")]
    pub first: bool,
    /// The trace of the turn that said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    pub state: LineState,
    /// The clip it became: its number on this Host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<u64>,
    /// The name of the clip's file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<String>,
    /// How many bytes the clip has, once it is whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// The engine that spoke it, and the voice: while it is being spoken, the ones that
    /// were asked first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    /// The number of the event its clip was announced with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<u64>,
    /// Its clip was announced to be played whichever agent is open: it had been held until
    /// its agent's turn came (the herald).
    #[serde(default, skip_serializing_if = "is_false")]
    pub across: bool,
    /// What an app last said of playing the clip (`play-start`, `play-ok`, `play-fail`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub played: Option<String>,
    /// The receipt the log copied. Older Hosts can read the playback status itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub queued_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
}

/// The lines of a reply: each part it marks for the ear, in pieces an engine takes. A reply
/// that marks nothing has none: what is not marked is read, not heard.
pub fn lines_of(
    reply: &str,
    turn: u64,
    text: &str,
    trace_id: Option<&str>,
    now_ms: i64,
) -> Vec<Line> {
    let name = reply.strip_prefix("r-").unwrap_or(reply);
    let mut lines = Vec::new();
    for block in speak_blocks(text, false) {
        for (place, piece) in spoken_chunks_for_tts(block.trim(), MOST_SIGNS)
            .into_iter()
            .enumerate()
        {
            lines.push(Line {
                id: format!("s-{name}-{}", lines.len() + 1),
                turn,
                reply: reply.to_string(),
                text: piece,
                first: place == 0,
                trace_id: trace_id.map(str::to_string),
                queued_at_ms: now_ms,
                ..Line::default()
            });
        }
    }
    lines
}

/// A line that was spoken to its end: how many bytes its clip has, and who spoke it. That
/// is the engine that was asked first, or the one that spoke when the first could not begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Said<'a> {
    pub bytes: u64,
    pub provider: &'a str,
    pub voice: &'a str,
}

/// Why a line cannot go the way it was asked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The agent has no such line.
    Unknown,
    /// The line does not stand where this begins: it was spoken, dropped, or taken already.
    NotNow,
}

impl Line {
    /// An engine takes the line: it is being spoken from now.
    pub fn claimed(&self, now_ms: i64) -> Result<Self, Refused> {
        if self.state != LineState::Queued {
            return Err(Refused::NotNow);
        }
        Ok(Self {
            state: LineState::Speaking,
            claimed_at_ms: Some(now_ms),
            ..self.clone()
        })
    }

    /// The line has a clip: its number, its file, the engine and the voice that are asked
    /// first, and the number of the event the clip was announced with. A line has one clip.
    pub fn begun(
        &self,
        clip: (u64, &str),
        asked: (&str, &str),
        event_id: Option<u64>,
    ) -> Result<Self, Refused> {
        if self.state != LineState::Speaking || self.clip_id.is_some() {
            return Err(Refused::NotNow);
        }
        Ok(Self {
            clip_id: Some(clip.0),
            clip: Some(clip.1.to_string()),
            provider: Some(asked.0.to_string()),
            voice: Some(asked.1.to_string()),
            event_id,
            ..self.clone()
        })
    }

    /// The line's clip is announced to the apps, with the event of this number: a clip
    /// that was held back when it was made (the herald), and whose turn has come. `across`:
    /// it is announced to be played whichever agent is open.
    pub fn announced(&self, event_id: u64, across: bool) -> Self {
        Self {
            event_id: Some(event_id),
            across,
            ..self.clone()
        }
    }

    /// The one who took the line is done with it: its clip is whole, or it was not spoken,
    /// or not all of it, and why. Whoever ends a line names the clip it made of it, or
    /// none when it made none: a line that waits again after its Host was opened anew, or
    /// that someone else took since, is not ended by the one who had it before.
    pub fn ended(
        &self,
        clip: Option<u64>,
        outcome: Result<Said<'_>, &str>,
        now_ms: i64,
    ) -> Result<Self, Refused> {
        if self.state != LineState::Speaking || self.clip_id != clip {
            return Err(Refused::NotNow);
        }
        let mut line = self.clone();
        line.ended_at_ms = Some(now_ms);
        match outcome {
            Ok(said) => {
                line.state = LineState::Spoken;
                line.bytes = Some(said.bytes);
                line.provider = Some(said.provider.to_string());
                line.voice = Some(said.voice.to_string());
            }
            Err(why) => {
                line.state = LineState::Failed;
                line.error = Some(why.chars().take(300).collect());
            }
        }
        Ok(line)
    }

    /// The line is taken back before anything spoke it.
    pub fn dropped(&self, now_ms: i64) -> Result<Self, Refused> {
        if self.state != LineState::Queued {
            return Err(Refused::NotNow);
        }
        Ok(Self {
            state: LineState::Dropped,
            ended_at_ms: Some(now_ms),
            ..self.clone()
        })
    }

    /// What an app says of playing the line's clip. A clip an app said it played to its
    /// end, or could not play, is not said to be waiting again: only what is said of
    /// playing it once more takes the place of that.
    pub fn played(&self, status: &str, error: Option<&str>) -> Self {
        let mut line = self.clone();
        let playing = status.starts_with("play-");
        if self.heard_or_given_up() && !playing {
            return line;
        }
        line.played = Some(status.to_string());
        if status == "play-fail" {
            line.error = Some(error.unwrap_or("").chars().take(300).collect());
        }
        line
    }

    /// Whether an app said it played the clip to its end, or could not play it.
    pub fn heard_or_given_up(&self) -> bool {
        matches!(self.played.as_deref(), Some("play-ok" | "play-fail"))
    }
}

/// Which clip an app means when it says something of playing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Meant {
    /// It names none by number: the clip is the one its address names.
    ByAddress,
    Clip(u64),
    /// A number no clip has.
    NoClip,
}

/// What an app sent for a clip's number is no number at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoNumber;

/// Reads the number of a clip as an app sends it, the way the Python Host does
/// (`int(clip_id)` unless it is null or empty): a number, a text of digits, a truth.
pub fn clip_meant(value: Option<&serde_json::Value>) -> Result<Meant, NoNumber> {
    use serde_json::Value;
    let number: i128 = match value {
        None | Some(Value::Null) => return Ok(Meant::ByAddress),
        Some(Value::String(text)) if text.is_empty() => return Ok(Meant::ByAddress),
        Some(Value::Bool(truth)) => i128::from(*truth),
        Some(Value::Number(number)) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(whole), _, _) => i128::from(whole),
            (_, Some(whole), _) => i128::from(whole),
            // Towards zero, as Python's `int()` cuts.
            #[allow(clippy::cast_possible_truncation)]
            (_, _, Some(float)) if float.is_finite() => float.trunc() as i128,
            _ => return Err(NoNumber),
        },
        Some(Value::String(text)) => crate::python::int(text).ok_or(NoNumber)?,
        Some(Value::Array(_) | Value::Object(_)) => return Err(NoNumber),
    };
    Ok(match u64::try_from(number) {
        // Nothing is numbered zero: the clip is looked for by its address.
        Ok(0) => Meant::ByAddress,
        Ok(clip) => Meant::Clip(clip),
        Err(_) => Meant::NoClip,
    })
}

/// What an app may say of a clip, in the contract's words.
pub const PLAYED: [&str; 7] = [
    "synthesized",
    "broadcast",
    "queued",
    "held",
    "play-start",
    "play-ok",
    "play-fail",
];

/// The lines an agent says aloud, as its log has them, in the order they were said.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpeechBook {
    lines: Arc<Vec<Line>>,
}

impl SpeechBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconstructs a `SpeechBook` from a persisted list of speech lines.
    pub fn from_lines(mut lines: Vec<Line>) -> Self {
        lines.shrink_to_fit();
        Self {
            lines: Arc::new(lines),
        }
    }

    /// Takes a line as a change left it.
    pub fn apply(&mut self, line: &Line) {
        self.apply_owned(line.clone());
    }

    /// Takes an owned line from log replay without cloning its payload.
    pub fn apply_owned(&mut self, line: Line) {
        let lines = Arc::make_mut(&mut self.lines);
        match lines.iter_mut().find(|known| known.id == line.id) {
            Some(known) => *known = line,
            None => lines.push(line),
        }
    }

    /// Takes an owned line during sequential log replay using an external id -> slot index so
    /// replaying large speech histories stays O(N) instead of O(N^2).
    pub fn apply_replay(
        &mut self,
        index: &mut std::collections::HashMap<String, usize>,
        line: Line,
    ) {
        let lines = Arc::make_mut(&mut self.lines);
        if let Some(&slot) = index.get(&line.id) {
            lines[slot] = line;
        } else {
            let slot = lines.len();
            index.insert(line.id.clone(), slot);
            lines.push(line);
        }
    }

    pub fn get(&self, id: &str) -> Option<&Line> {
        self.lines.iter().find(|line| line.id == id)
    }

    /// The line that became the clip with this number.
    pub fn by_clip(&self, clip_id: u64) -> Option<&Line> {
        self.lines.iter().find(|line| line.clip_id == Some(clip_id))
    }

    /// The line whose clip's file has this name.
    pub fn by_file(&self, name: &str) -> Option<&Line> {
        self.lines
            .iter()
            .find(|line| line.clip.as_deref() == Some(name))
    }

    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// The line that is spoken next: the oldest that waits, when none of the agent's is
    /// being spoken. One line of an agent at a time, in the order they were said.
    pub fn next(&self) -> Option<&Line> {
        if self
            .lines
            .iter()
            .any(|line| line.state == LineState::Speaking)
        {
            return None;
        }
        self.lines
            .iter()
            .find(|line| line.state == LineState::Queued)
    }

    /// Whether any line is currently queued or being spoken aloud.
    pub fn has_active(&self) -> bool {
        self.lines
            .iter()
            .any(|line| matches!(line.state, LineState::Queued | LineState::Speaking))
    }

    /// The lines that still wait.
    pub fn waiting(&self) -> impl Iterator<Item = &Line> {
        self.lines
            .iter()
            .filter(|line| line.state == LineState::Queued)
    }

    /// The lines of one reply, in the order they were said.
    pub fn of_reply<'a>(&'a self, reply: &'a str) -> impl Iterator<Item = &'a Line> {
        self.lines.iter().filter(move |line| line.reply == reply)
    }

    /// What a Host that was started again makes of the lines it finds unspoken. One an
    /// engine was speaking when it went waits again when it was begun a moment ago, and is
    /// over when it was begun long ago. One that has waited for longer than a Host is
    /// away for an update is not spoken any more. Answers the lines as they stand now, for
    /// the log.
    pub fn after_a_restart(&self, now_ms: i64) -> Vec<Line> {
        let mut changed = Vec::new();
        for line in self.lines.iter() {
            match line.state {
                LineState::Speaking => {
                    let mut line = line.clone();
                    let begun = line.claimed_at_ms.unwrap_or(line.queued_at_ms);
                    if now_ms - begun <= BEGUN_AGAIN_WITHIN_MS {
                        line.state = LineState::Queued;
                        line.claimed_at_ms = None;
                        (line.clip_id, line.clip, line.event_id) = (None, None, None);
                        line.playback_revision = None;
                        (line.provider, line.voice) = (None, None);
                    } else {
                        line.state = LineState::Failed;
                        line.error = Some(CUT_OFF.to_string());
                        line.ended_at_ms = Some(now_ms);
                    }
                    changed.push(line);
                }
                LineState::Queued if now_ms - line.queued_at_ms > WAITS_AT_MOST_MS => {
                    let mut line = line.clone();
                    line.state = LineState::Dropped;
                    line.error = Some(WAITED_TOO_LONG.to_string());
                    line.ended_at_ms = Some(now_ms);
                    changed.push(line);
                }
                _ => {}
            }
        }
        changed
    }

    /// Forgets the lines that were over before `before_ms`. The log keeps them.
    pub fn forget_before(&mut self, before_ms: i64) {
        if self.lines.iter().any(|line| {
            line.state.is_over() && line.ended_at_ms.unwrap_or(line.queued_at_ms) < before_ms
        }) {
            let lines = Arc::make_mut(&mut self.lines);
            lines.retain(|line| {
                !line.state.is_over() || line.ended_at_ms.unwrap_or(line.queued_at_ms) >= before_ms
            });
            lines.shrink_to_fit();
        }
    }
}

/// Which of these lines' clips are offered again to an app that asks what it missed, in
/// the order they were announced: the ones an app said it holds back, and the newest few
/// that were announced a moment ago and that no app said it played to the end or could not
/// play. A clip no engine finished is not offered (the Python Host's `recoverable_events`).
/// Answers their places in `lines`.
pub fn offered_again(lines: &[&Line], now_ms: i64) -> Vec<usize> {
    // A clip that is held back for its agent's turn was not announced, and is not offered.
    let announced = |place: &usize| {
        let line = lines[*place];
        line.clip_id.is_some() && line.event_id.is_some() && line.state != LineState::Failed
    };
    // The newest first: by the event that announced the clip, then by the clip's number.
    let mut newest: Vec<usize> = (0..lines.len()).filter(announced).collect();
    newest.sort_by_key(|place| std::cmp::Reverse((lines[*place].event_id, lines[*place].clip_id)));
    let held = |place: &&usize| lines[**place].played.as_deref() == Some("held");
    let recent = |place: &&usize| {
        let line = lines[**place];
        let at = line.claimed_at_ms.unwrap_or(line.queued_at_ms);
        at >= now_ms - OFFERED_AGAIN_WITHIN_MS
            && line.played.as_deref() != Some("held")
            && !line.heard_or_given_up()
    };
    let mut offered: Vec<usize> = newest
        .iter()
        .filter(held)
        .take(HELD_AT_MOST)
        .copied()
        .collect();
    offered.extend(newest.iter().filter(recent).take(OFFERED_AGAIN_AT_MOST));
    offered.sort_by_key(|place| (lines[*place].event_id, lines[*place].clip_id));
    offered
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "spoken_tests.rs"]
mod tests;
