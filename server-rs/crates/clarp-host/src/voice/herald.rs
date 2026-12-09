//! The herald (hand-raising for background agents) and outside-a-turn clips.

use std::path::PathBuf;
use std::sync::Arc;

use clarp_kernel::cartesia_language::Language;
use clarp_kernel::herald::{self, Attempt, Moment, Play};
use clarp_kernel::said;
use clarp_speech::speak::{Mute, Speaker, said_by_the_first_that_can};
use serde_json::{Value, json};
use toml::Table;

use super::profile::{Chosen, chosen, speaker};
use super::{
    HERALD_FILE, HeldClip, Mouth, OutsideClip, SpeechUse, member_by_agent_id, save_outside_clip,
};
use crate::fleet::{AgentRecord, Directory, Member};
use crate::wire;

// ---- the herald --------------------------------------------------------------------------------

pub(super) fn add_opening_tag(event: &mut Value, tag: &Value) {
    if let Some(fields) = tag["tag"].as_object() {
        for (k, v) in fields {
            event[k] = v.clone();
        }
    }
}

/// The session of the agent that is open; empty when none is.
pub(super) fn open_session(directory: &Directory) -> String {
    let open = directory
        .focus
        .as_deref()
        .and_then(|open| member_by_agent_id(directory, open));
    open.map_or_else(String::new, |member| member.record.session.clone())
}

/// How the owner has set the herald.
pub(super) fn herald_settings(directory: &Directory) -> herald::Settings {
    herald::Settings::stored(
        directory.setting(herald::DISABLED_KEY),
        directory.setting(herald::SHORT_KEY),
        directory.setting(herald::BYPASS_KEY),
    )
}

impl Mouth {
    /// Tells the apps of what the herald says is played now, in its order, and writes on
    /// each clip's line the event it was told with. `this` is a clip whose line is written
    /// by whoever asks (it is being begun): the event it was told with is answered, when it
    /// is among them. `herald_file` is the herald's own clip, when one was made.
    pub(super) fn tell(
        &self,
        directory: &Directory,
        plays: Vec<Play<HeldClip>>,
        this: Option<u64>,
        herald_file: Option<&str>,
    ) -> Option<u64> {
        let mut told_this = None;
        for play in plays {
            match play {
                Play::Herald { session } => {
                    if let Some(name) = herald_file {
                        self.hub
                            .publish(wire::herald(&session, name), self.now_ms());
                    }
                }
                Play::Clip {
                    clip: held, across, ..
                } => {
                    let Some(member) = member_by_agent_id(directory, &held.agent_id) else {
                        continue;
                    };
                    let trace = held.trace_id.as_deref();
                    let event = if across {
                        wire::audio_across(&member.record, held.clip, &held.name, trace)
                    } else {
                        wire::audio(&member.record, held.clip, &held.name, trace)
                    };
                    let event_id = self.hub.publish(event, self.now_ms());
                    if this == Some(held.clip) {
                        told_this = Some(event_id);
                    } else {
                        member.agent.line_announced(held.clip, event_id, across);
                    }
                }
            }
        }
        told_this
    }

    /// An agent raises its hand: the herald's words in the agent's own voice, in a clip of
    /// their own; then what the herald says of it is played. When the user has turned to
    /// the agent meanwhile, the clip is nobody's.
    pub(super) async fn raise(self: Arc<Self>, attempt: Attempt, member: Arc<Member>) {
        let made = self.herald_clip(&member.record).await;
        let mut heralding = self.herald.lock().await;
        let directory = self.fleet.directory();
        let open = open_session(&directory);
        let at = Moment {
            open: &open,
            now_ms: self.now_ms(),
        };
        let plays = heralding.made(&attempt, made.is_some(), at);
        let played = plays.iter().any(|play| matches!(play, Play::Herald { .. }));
        let name = made.as_ref().map(|(name, _)| name.as_str());
        self.tell(&directory, plays, None, name);
        drop(heralding);
        if let (Some((_, path)), false) = (made, played) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The herald's clip for an agent: its name and its file. `None`: nothing on this Host
    /// can say it now.
    async fn herald_clip(&self, record: &AgentRecord) -> Option<(String, PathBuf)> {
        let text = herald::words(&record.persona, &record.session);
        self.clip_of(record, text, OutsideClip::Herald).await
    }

    /// A line an agent says outside any turn, in its own voice, as a clip of its own: the
    /// name of its file, which `/audio/<name>` hands out. A ring's opening line is one: it
    /// is voiced when the ring is placed, so that answering plays it at once. `None`:
    /// nothing on this Host can say it now.
    pub async fn said_outside_a_turn(&self, record: &AgentRecord, text: &str) -> Option<String> {
        let made = self
            .clip_of(record, text.to_string(), OutsideClip::RingOpening)
            .await;
        made.map(|(name, _)| name)
    }

    /// Something said aloud outside every turn and told to the apps at once, as a clip
    /// that is played whichever agent is open: a question the router of spoken messages
    /// asks as an agent, or a word of its own (a speaker with no session). Where nothing on
    /// this Host can say it, nothing is said. Answers whether it was.
    pub(crate) async fn announce(&self, speaker: &AgentRecord, text: &str) -> bool {
        let Some((name, _)) = self
            .clip_of(speaker, text.to_string(), OutsideClip::Announcement)
            .await
        else {
            return false;
        };
        let session = Some(speaker.session.as_str()).filter(|session| !session.is_empty());
        self.hub
            .publish(wire::announcement(session, &name), self.now_ms());
        true
    }

    /// Plays again what an agent last said aloud: its newest clip, told to the apps once
    /// more. Answers whether it has one.
    pub(crate) async fn again(&self, member: &Member) -> bool {
        let view = member.agent.view();
        let lines = view.speech.lines().iter().rev();
        let last = lines
            .filter_map(|line| Some((line.turn, wire::audio_kept(&member.record, line)?)))
            .next();
        let Some((turn, mut clip)) = last else {
            return false;
        };
        self.tag_opening(&mut clip, turn).await;
        clip["replay"] = json!(true);
        self.hub.publish(clip, self.now_ms());
        true
    }

    /// A clip of `text` in an agent's voice: its name and its file.
    async fn clip_of(
        &self,
        record: &AgentRecord,
        text: String,
        purpose: OutsideClip,
    ) -> Option<(String, PathBuf)> {
        // Nothing is said in the voice of an agent whose words stay off the cloud.
        if !record.speaks_to_cloud() {
            return None;
        }
        let directory = self.fleet.directory();
        let (owners, view) = match self.cached_speech_snapshot(&directory) {
            Some(hit) => hit,
            None => {
                let owners = self.owners_shared(&directory);
                let view = Arc::new(self.speech_view(&owners));
                (owners, view)
            }
        };
        let mut agent = speaker(record);
        let prefix = match purpose {
            OutsideClip::Herald => {
                agent.stored = Some(herald::voice_input(&record.voice_id));
                HERALD_FILE
            }
            OutsideClip::RingOpening if !said::has_voice(agent.stored) => {
                // A voice named by the agent's route speaks even when its stored map is empty.
                view.voices
                    .route(agent.who)
                    .voice
                    .filter(|voice| !voice.is_empty())?;
                ""
            }
            OutsideClip::Announcement if !said::has_voice(agent.stored) => return None,
            OutsideClip::RingOpening | OutsideClip::Announcement => "",
        };
        let Chosen::By(by) = chosen(&view, &owners, agent) else {
            return None;
        };
        let engines = by
            .iter()
            .filter_map(|(provider, voice)| {
                Some((
                    self.engine_for_agent(&owners, provider, &directory, record)?,
                    voice.clone(),
                ))
            })
            .collect();
        self.make_clip(record, text, prefix, engines, false)
            .await
            .ok()
            .flatten()
            .map(|(name, path, _)| (name, path))
    }

    pub(crate) async fn make_announcement(
        &self,
        record: &AgentRecord,
        text: String,
        owners: &Table,
        voice: &clarp_kernel::router::phrases::Voice,
        primary: bool,
        cartesia: Option<Language>,
    ) -> Result<Option<(String, Option<Vec<u8>>)>, Mute> {
        if !said::has_voice(Some(&record.voice_id)) || !record.speaks_to_cloud() {
            return Ok(None);
        }
        let engine = self
            .has_key(&voice.provider, owners)
            .then(|| self.engine(owners, &voice.provider, SpeechUse::Turn, cartesia))
            .flatten();
        let engines = engine
            .into_iter()
            .map(|engine| (engine, voice.voice.clone()))
            .collect();
        Ok(self
            .make_clip(record, text, "", engines, primary)
            .await?
            .map(|(name, _, bytes)| (name, bytes)))
    }

    async fn make_clip(
        &self,
        record: &AgentRecord,
        text: String,
        prefix: &'static str,
        engines: Vec<(Box<dyn Speaker>, String)>,
        retain: bool,
    ) -> Result<Option<(String, PathBuf, Option<Vec<u8>>)>, Mute> {
        let (audio, session, now) = (self.audio.clone(), record.session.clone(), self.now_ms());
        let made = tokio::task::spawn_blocking(move || {
            let listed: Vec<(&dyn Speaker, &str)> = engines
                .iter()
                .map(|(engine, voice)| (engine.as_ref(), voice.as_str()))
                .collect();
            let mut sound = Vec::new();
            let said = said_by_the_first_that_can(&listed, &text, &mut |piece| {
                sound.extend_from_slice(piece);
            });
            said?;
            let clip = save_outside_clip(&audio, &session, now, prefix, &sound);
            Ok(clip.map(|(name, path)| {
                let keep = retain && sound.len() <= clarp_kernel::router::phrases::MAX_CLIP;
                (name, path, keep.then_some(sound))
            }))
        });
        made.await.unwrap_or(Ok(None))
    }

    /// The user opened an agent: what the herald held of it is played.
    pub(crate) async fn opened(&self, session: &str) {
        let mut heralding = self.herald.lock().await;
        let plays = heralding.opened(session);
        self.tell(&self.fleet.directory(), plays, None, None);
    }

    /// A message went to an agent: for a minute its answer is the one that is waited for,
    /// and what the herald held of it is played.
    pub(crate) async fn sent(&self, session: &str) {
        let mut heralding = self.herald.lock().await;
        let plays = heralding.sent(session, self.now_ms());
        self.tell(&self.fleet.directory(), plays, None, None);
    }

    /// The user said something. A yes with the name of an agent whose hand is up lets what
    /// it holds be played; a no leaves it held. Answers whether it was one of the two: what
    /// was said is then a word to the herald, and no message for an agent.
    pub(crate) async fn heard(&self, text: &str) -> bool {
        let mut heralding = self.herald.lock().await;
        let directory = self.fleet.directory();
        let name_of = |session: &str| -> String {
            let member = directory.by_session(session);
            member.map_or_else(String::new, |member| member.record.persona.clone())
        };
        let (granted, declined, plays) = heralding.said(text, &name_of);
        self.tell(&directory, plays, None, None);
        !(granted.is_empty() && declined.is_empty())
    }
}
