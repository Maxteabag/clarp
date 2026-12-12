//! Per-agent speaking loop, TTS engine construction, and streaming clip synthesis.

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use clarp_kernel::cartesia_language::{self, Language};
use clarp_kernel::herald::{Moment, Taken};
use clarp_kernel::languages;
use clarp_kernel::said::{self, Who};
use clarp_kernel::spoken::Line;
use clarp_kernel::voice_profile;
use clarp_speech::cartesia::Cartesia;
use clarp_speech::gemini::{Gemini, Surface};
use clarp_speech::speak::{Mute, Speaker, said_by_the_first_that_can};
use serde_json::Value;
use tokio::sync::watch;
use toml::Table;

use super::herald::{add_opening_tag, herald_settings, open_session};
use super::organization::{self, Route};
use super::profile::{Chosen, chosen, eleven_model, google_code, key_of, speaker, speech_view_with};
use super::serve::{file_etag, remember_clip_owner};
use super::{
    CLOUD_SPEECH_OFF, GROWING_INITIAL_CAP, Growing, GrowingBytes, HeldClip, Made, Mouth, Progress,
    SPEECH_OFF, SpeechUse, env_keys_mask, google_named_in, member_by_agent_id,
};
use crate::agent::Spoke;
use crate::fleet::{AgentRecord, Directory, Member};
use crate::owner;
use crate::wire;

impl Mouth {
    pub(super) fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Growing>>> {
        self.growing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The clip with this number, when it is being made here or was a moment ago.
    pub(super) fn growing(&self, clip: u64) -> Option<Arc<Growing>> {
        self.held().get(&clip).cloned()
    }

    /// The clip whose file has this name, while it is being made.
    pub(super) fn growing_named(&self, name: &str) -> Option<Arc<Growing>> {
        let held = self.held();
        let found = held.values().find(|growing| growing.name == name);
        found
            .filter(|growing| growing.now().made == Made::Making)
            .cloned()
    }

    pub(super) fn recent_by_clip(&self, clip: u64) -> Option<Bytes> {
        self.recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_clip(clip)
    }

    pub(super) fn recent_by_name(&self, name: &str) -> Option<(Bytes, Option<String>)> {
        self.recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_name(name)
    }

    pub(super) fn cartesia_language(&self, directory: &Directory, who: Who<'_>, model: &str) -> Language {
        let overrides = languages::languages(directory.setting(languages::AGENT_LANGUAGES_KEY));
        let default =
            languages::selected(directory.setting(languages::LANGUAGE_KEY), &self.language);
        let first = cartesia_language::agent_speech_language(&overrides, Some(who), &default);
        cartesia_language::language_for(first, model)
    }

    pub(super) fn engine_for_agent(
        &self,
        file: &Table,
        provider: &str,
        directory: &Directory,
        record: &AgentRecord,
        line_id: &str,
    ) -> Option<Box<dyn Speaker>> {
        if provider == super::central::ENGINE {
            return Some(
                self.central
                    .speaker(format!("agent:{}:{line_id}", record.agent_id)),
            );
        }
        let cartesia = (provider == said::CARTESIA).then(|| {
            self.cartesia_language(directory, speaker(record).who, &owner::cartesia_model(file))
        });
        self.engine(file, provider, SpeechUse::Turn, cartesia)
    }

    /// An engine of this Host, with its key read where the owner keeps it at the moment it
    /// is needed.
    pub(super) fn engine(
        &self,
        file: &Table,
        provider: &str,
        usage: SpeechUse,
        cartesia: Option<Language>,
    ) -> Option<Box<dyn Speaker>> {
        let keys = self.owner.clone();
        let key = key_of(provider, file);
        let read = Box::new(move || keys.key(key));
        match provider {
            "google" => {
                // Both legs must stay on the same side of the stand-in boundary.
                if self.google_at.is_empty() != self.google_token_at.is_empty() {
                    return None;
                }
                let owner = self.owner.clone();
                Some(Box::new(clarp_speech::google_voice::GoogleVoice {
                    endpoint: self.google_at.clone(),
                    token_url: self.google_token_at.clone(),
                    allowed: clarp_kernel::voices::google_has,
                    account: Box::new(move || {
                        let shared = owner.read_shared();
                        let empty;
                        let file: &Table = match shared.as_deref() {
                            Some(table) => table,
                            None => {
                                empty = Table::new();
                                &empty
                            }
                        };
                        if let Some(code) = owner.google_refusal(file) {
                            return Err(code.into());
                        }
                        owner::google_voice_account(file).map_err(str::to_string)
                    }),
                }))
            }
            said::ELEVENLABS => Some(Box::new(clarp_speech::eleven_voice::ElevenVoice {
                key: read,
                model: if usage == SpeechUse::VoicePreview {
                    clarp_voice::profile::PREVIEW_ELEVEN_MODEL.into()
                } else {
                    eleven_model(file)
                },
                speed: if usage == SpeechUse::VoicePreview {
                    clarp_voice::profile::PREVIEW_ELEVEN_SPEED
                } else {
                    file.get("elevenlabs")
                        .and_then(|v| v.get("speed"))
                        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|n| n as f64)))
                        .unwrap_or(clarp_voice::profile::DEFAULT_ELEVEN_SPEED)
                },
                base: self.eleven_at.clone(),
                file: usage == SpeechUse::TextPreview,
            })),
            "deepgram" => Some(Box::new(clarp_speech::deepgram_voice::DeepgramVoice {
                key: read,
                base: self.deepgram_at.clone(),
            })),
            said::CARTESIA => {
                let language = cartesia?;
                let engine = Cartesia::new(owner::cartesia_model(file), language.code, read)
                    .with_language_fallback(language.unsupported);
                Some(Box::new(match self.cartesia_at.as_str() {
                    "" => engine,
                    stand_in => engine.at(stand_in),
                }))
            }
            said::GEMINI => {
                let choice = owner::gemini(file);
                let surface = if choice.vertex {
                    Surface::Vertex
                } else {
                    Surface::GeminiApi
                };
                let engine = Gemini::new(choice.model, surface, read);
                Some(Box::new(match self.gemini_at.as_str() {
                    "" => engine,
                    stand_in => engine.at(stand_in),
                }))
            }
            _ => None,
        }
    }

    pub(super) fn claim_speaker(&self, agent_id: &str) -> bool {
        let mut active = self
            .speaking_agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = active.get_mut(agent_id) {
            *pending = true;
            return false;
        }
        active.insert(agent_id.to_owned(), false);
        true
    }

    fn finish_speaker(&self, agent_id: &str) -> bool {
        let mut active = self
            .speaking_agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = active.get_mut(agent_id)
            && *pending
        {
            *pending = false;
            return true;
        }
        active.remove(agent_id);
        false
    }

    fn next_clip_number(&self) -> u64 {
        let mut newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
        let now = u64::try_from(self.now_ms()).unwrap_or(0);
        let number = now.max(*newest + 1);
        *newest = number;
        number
    }

    /// A new clip of this agent's: its number, its name, and its file, which is empty.
    pub(super) fn new_clip(&self, session: &str) -> std::io::Result<(u64, String, PathBuf, std::fs::File)> {
        let mut ensured_dir = false;
        loop {
            let number = self.next_clip_number();
            let name = said::clip_name(Some(session), i64::try_from(number).unwrap_or(i64::MAX));
            let path = self.audio.join(&name);
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            match made {
                Ok(file) => return Ok((number, name, path, file)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) if !ensured_dir && error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(&self.audio)?;
                    ensured_dir = true;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Says an agent's lines for as long as it has one that waits. An agent's lines are
    /// taken one at a time, so whoever else speaks for it meanwhile finds nothing to take.
    pub(super) async fn speak_for(self: Arc<Self>, agent_id: String) {
        loop {
            loop {
                // A few at once: the rest wait here, before a line is taken, so that a line
                // that was taken is one that is being said.
                let _slot = self.at_once.acquire().await;
                let directory = self.fleet.directory();
                let Some(member) = member_by_agent_id(&directory, &agent_id) else {
                    break;
                };
                let Ok(Some(claimed)) = member.agent.claim_line().await else {
                    break;
                };
                let looked_at = directory.focus.as_deref() == Some(agent_id.as_str());
                Self::say(&self, member, claimed.line, claimed.owner_reply, looked_at).await;
            }
            if !self.finish_speaker(&agent_id) {
                return;
            }
        }
    }

    /// A line nothing said, or not all of it: it is over, and why is written. The apps are
    /// told when their user should know.
    /// `told`: why, as the agent's profile says it, and the provider that would have said it;
    /// a turn is told once a reason (`voice_profile::Outcomes`), in words made from the reason
    /// and the provider's name, never from an engine's text. Nothing: nobody is told.
    async fn unsaid(
        &self,
        member: &Member,
        line: &Line,
        clip: Option<u64>,
        why: &str,
        told: Option<(&'static str, String)>,
    ) {
        let ended = member
            .agent
            .line_ended(line.id.clone(), clip, Err(why.to_string()));
        let Some((reason, provider)) = told else {
            let _ = ended.await;
            return;
        };
        if !matches!(ended.await, Ok(true)) {
            return;
        }
        let record = &member.record;
        let trace = line.trace_id.as_deref().unwrap_or("");
        let now = self.now_ms();
        let (first, partly) = {
            let mut outcomes = self.outcomes();
            let partly = outcomes.partly(&record.agent_id, trace, now);
            (outcomes.tell(&record.agent_id, trace, reason, now), partly)
        };
        if !first {
            return;
        }
        let code = google_code(why).unwrap_or_default();
        let label = voice_profile::provider_row(&provider).0;
        let label = if provider.is_empty() {
            String::new()
        } else {
            label
        };
        let message = voice_profile::google_words(&code).map_or_else(
            || voice_profile::not_spoken_words(reason, &label, &record.persona, partly),
            str::to_string,
        );
        let event = wire::tts_error(record, &message, reason, &provider, trace);
        self.hub.publish(event, now);
    }

    fn outcomes(&self) -> std::sync::MutexGuard<'_, voice_profile::Outcomes> {
        self.outcomes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn opening_audio(
        &self,
        agent: &str,
        turn: u64,
    ) -> Result<Option<Value>, crate::agent::Unavailable> {
        let _guard = self.binding_admission.read().await;
        self.fleet
            .opening_audio(agent, turn)
            .await?
            .map(|raw| {
                serde_json::from_slice(&raw)
                    .map_err(|e| crate::agent::Unavailable::new(e.to_string()))
            })
            .transpose()
    }

    pub(super) async fn tag_opening(&self, event: &mut Value, turn: u64) {
        let Ok(Some(tag)) = self
            .opening_audio(event["agent_id"].as_str().unwrap_or(""), turn)
            .await
        else {
            return;
        };
        add_opening_tag(event, &tag);
    }

    pub(crate) async fn uses_managed(self: &Arc<Self>, record: &AgentRecord) -> bool {
        if !matches!(self.speech_route(Some(record)), Route::Personal) {
            return true;
        }
        if self.central.model().is_none() {
            return false;
        }
        let (_, view) = self.speech_snapshot(&self.fleet.directory()).await;
        view.voices.route(speaker(record).who).provider == super::central::ENGINE
    }

    pub(super) async fn speech_snapshot(
        self: &Arc<Self>,
        directory: &Arc<Directory>,
    ) -> (Arc<Table>, Arc<voice_profile::HostView>) {
        if let Some(hit) = self.cached_speech_snapshot(directory) {
            return hit;
        }
        let mouth = Arc::clone(self);
        let dir = Arc::clone(directory);
        tokio::task::spawn_blocking(move || {
            let stamp = mouth.speech_cache_stamp();
            let env_mask = env_keys_mask();
            let owners = mouth.owners_shared(&dir);
            let voices = owner::voices(&owners);
            let named_google = google_named_in(&voices);
            let refusal = named_google
                .then(|| mouth.owner.google_refusal(&owners))
                .flatten();
            let view = Arc::new(mouth.central.apply(speech_view_with(
                &owners,
                voices,
                &|provider| mouth.has_key(provider, &owners),
                refusal,
            )));
            if !named_google && let Some(stamp) = stamp {
                mouth.store_speech_snapshot(
                    stamp,
                    &dir,
                    env_mask,
                    Arc::clone(&owners),
                    Arc::clone(&view),
                );
            }
            (owners, view)
        })
        .await
        .unwrap_or_else(|_| {
            let owners = self.owners_shared(directory);
            let view = Arc::new(self.speech_view(&owners));
            (owners, view)
        })
    }

    /// Says one line. Replies to the owner and bound call openings are offered at
    /// once. The herald decides when to offer the other lines.
    async fn say(
        self: &Arc<Self>,
        member: &Arc<Member>,
        line: Line,
        owner_reply: bool,
        looked_at: bool,
    ) {
        // A clip's event number is kept in its line. Do not offer the clip
        // until the event history can publish that number.
        if self.hub.event_numbers_pending() {
            self.hub.event_numbers_ready().await;
        }
        let record = &member.record;
        // An agent whose words stay off speech providers in the cloud is not spoken: this Host
        // has no engine that speaks on this machine.
        if !record.speaks_to_cloud() {
            return self
                .unsaid(member, &line, None, CLOUD_SPEECH_OFF, None)
                .await;
        }
        // An agent whose call's binding was not recovered speaks only once it is: tried now.
        if !self.held.may_speak(&record.agent_id).await {
            return self
                .unsaid(member, &line, None, "opening lookup unavailable", None)
                .await;
        }
        let directory = self.fleet.directory();
        let (opening_res, (owners, view)) = tokio::join!(
            self.opening_audio(&record.agent_id, line.turn),
            self.speech_snapshot(&directory),
        );
        let opening = match opening_res {
            Ok(None) => None,
            Ok(Some(tag)) if tag["skip"] != true => Some(tag),
            Ok(Some(_)) => {
                return self
                    .unsaid(member, &line, None, "listen-first opening fenced", None)
                    .await;
            }
            Err(_) => {
                return self
                    .unsaid(member, &line, None, "opening lookup unavailable", None)
                    .await;
            }
        };
        let (selection, managed) = match self.speech_route(Some(record)) {
            Route::Personal => (chosen(&view, &owners, speaker(record)), None),
            Route::Managed(endpoint) if !voice_profile::speech_off(&view, speaker(record)) => {
                let voice = (organization::PROVIDER.into(), organization::VOICE.into());
                (Chosen::By(vec![voice]), Some(endpoint))
            }
            _ => (Chosen::Silent, None),
        };
        let (by, unavailable) = match selection {
            Chosen::Silent => return self.unsaid(member, &line, None, SPEECH_OFF, None).await,
            Chosen::Nobody {
                why,
                reason,
                provider,
            } => {
                let route = view.voices.route(speaker(record).who);
                if reason == voice_profile::PROVIDER_OFF
                    || route.fallback.is_empty()
                    || route.provider == super::central::ENGINE
                {
                    let told = Some((reason, provider));
                    return self.unsaid(member, &line, None, &why, told).await;
                }
                (
                    vec![(route.provider, route.voice.unwrap_or_default())],
                    Some(why),
                )
            }
            Chosen::By(by) => (by, None),
        };
        let organization_voice = managed.is_some();
        let engines: Vec<(Box<dyn Speaker>, String, String)> = if let Some(endpoint) = managed {
            vec![(Box::new(endpoint), by[0].1.clone(), by[0].0.clone())]
        } else {
            by.iter()
                .filter_map(|(provider, voice)| {
                    Some((
                        self.engine_for_agent(&owners, provider, &directory, record, &line.id)?,
                        voice.clone(),
                        provider.clone(),
                    ))
                })
                .collect()
        };
        let text = said::announced(&line.text, line.first, &record.persona, looked_at);
        let mouth_clip = Arc::clone(self);
        let session_name = record.session.clone();
        let new_clip = tokio::task::spawn_blocking(move || mouth_clip.new_clip(&session_name))
            .await
            .unwrap_or_else(|_| Err(std::io::Error::other("clip creation thread ended")));
        let (clip, name, path, mut file) = match new_clip {
            Ok(new) => new,
            Err(error) => {
                let why = format!("the clip's file could not be made: {error}");
                let told = Some((voice_profile::HOST_FAILED, String::new()));
                return self.unsaid(member, &line, None, &why, told).await;
            }
        };
        remember_clip_owner(clip, &record.agent_id);
        let start = Progress {
            bytes: 0,
            made: Made::Making,
        };
        let growing = Arc::new(Growing {
            name: name.clone(),
            path: path.clone(),
            progress: watch::channel(start).0,
            bytes: Mutex::new(GrowingBytes::Building(Vec::with_capacity(
                GROWING_INITIAL_CAP,
            ))),
        });
        self.held().insert(clip, growing.clone());
        let direct = owner_reply || opening.is_some();
        let (begun, raised) = if direct {
            // The file is reachable as it grows. Give the listener its event before
            // waiting for the agent's clip write or beginning synthesis.
            let mut event = wire::audio(record, clip, &name, line.trace_id.as_deref());
            if let Some(tag) = &opening {
                add_opening_tag(&mut event, tag);
            }
            let event_id = self.hub.publish(event, self.now_ms());
            let begun = member.agent.line_begun(
                line.id.clone(),
                (clip, name),
                by[0].clone(),
                Some(event_id),
            );
            (begun, None)
        } else {
            let ours = HeldClip {
                agent_id: record.agent_id.clone(),
                clip,
                name: name.clone(),
                trace_id: line.trace_id.clone(),
            };
            let signs = i64::try_from(text.chars().count()).unwrap_or(i64::MAX);
            let mut heralding = self.herald.lock().await;
            let directory = self.fleet.directory();
            let open = open_session(&directory);
            let at = Moment {
                open: &open,
                now_ms: self.now_ms(),
            };
            let settings = herald_settings(&directory);
            let taken =
                heralding.ingest((&record.session, ours), (Some(signs), true), at, settings);
            let (event_id, raised) = match taken {
                Taken::Decided(plays) => (self.tell(&directory, plays, Some(clip), None), None),
                Taken::Raise(attempt) => (None, Some(attempt)),
            };
            let begun =
                member
                    .agent
                    .line_begun(line.id.clone(), (clip, name), by[0].clone(), event_id);
            (begun, raised)
        };
        if !matches!(begun.await, Ok(true)) {
            if !direct {
                self.herald
                    .lock()
                    .await
                    .withdraw(&record.session, |held| held.clip == clip);
            }
            growing.progress.send_replace(Progress {
                bytes: 0,
                made: Made::Failed,
            });
            self.held().remove(&clip);
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Some(attempt) = raised {
            // The agent raises its hand while its reply is being said into the clip.
            tokio::spawn(self.clone().raise(attempt, member.clone()));
        }
        let sink = growing.clone();
        let started = self
            .hub
            .capture
            .as_ref()
            .filter(|c| c.settings().allows("voice"))
            .map(|_| std::time::Instant::now());
        let made = tokio::task::spawn_blocking(move || {
            if let Some(why) = unavailable {
                return (Err((why, false)), 0, None);
            }
            let listed: Vec<(&dyn Speaker, &str)> = engines
                .iter()
                .map(|(engine, voice, _)| (engine.as_ref(), voice.as_str()))
                .collect();
            let mut written = 0_u64;
            let mut broken: Option<String> = None;
            let said = said_by_the_first_that_can(&listed, &text, &mut |piece| {
                if broken.is_some() {
                    return;
                }
                match file.write_all(piece) {
                    Ok(()) => {
                        written += piece.len() as u64;
                        sink.push_bytes(piece);
                        sink.progress.send_replace(Progress {
                            bytes: written,
                            made: Made::Making,
                        });
                    }
                    Err(error) => broken = Some(error.to_string()),
                }
            });
            let spoke = match (said, broken) {
                (_, Some(error)) => Err((format!("the clip could not be written: {error}"), true)),
                (Ok((place, _)), None) => Ok((engines[place].2.clone(), engines[place].1.clone())),
                (Err(Mute::Unavailable(why) | Mute::Failed { why, .. }), None) => Err((why, false)),
            };
            let etag = if spoke.is_ok() {
                file.metadata().ok().map(|meta| file_etag(&meta))
            } else {
                None
            };
            (spoke, written, etag)
        });
        let (spoke, written, etag) = match made.await {
            Ok(made) => made,
            Err(_) => (
                Err(("the engine's thread ended".to_string(), true)),
                0,
                None,
            ),
        };
        if let Some(c) = &self.hub.capture {
            c.synthesis(self.now_ms(), spoke.is_ok(), written, started);
        }
        let frozen = if spoke.is_ok() {
            growing.freeze()
        } else {
            None
        };
        // Whoever plays the clip as it grows hears at once that it grows no more.
        growing.progress.send_replace(Progress {
            bytes: written,
            made: match spoke {
                Ok(_) => Made::Whole,
                Err(_) => Made::Failed,
            },
        });
        if let Some(bytes) = frozen {
            self.recent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(clip, growing.name.clone(), bytes, etag);
        }
        match spoke {
            Ok((provider, voice)) => {
                let trace = line.trace_id.as_deref().unwrap_or("");
                let now = self.now_ms();
                self.outcomes().spoke(&record.agent_id, trace, now);
                let said = Spoke {
                    bytes: written,
                    provider,
                    voice,
                };
                let _ = member
                    .agent
                    .line_ended(line.id.clone(), Some(clip), Ok(said))
                    .await;
            }
            Err((why, host_failed)) => {
                // A clip nothing came of is no file before anybody is told so, and is not
                // played later either.
                if !direct {
                    self.herald
                        .lock()
                        .await
                        .withdraw(&record.session, |held| held.clip == clip);
                }
                if written == 0 {
                    let _ = std::fs::remove_file(&path);
                }
                // Why, as the agent's profile says it, or an outage of the engine; Google's
                // own code decides for itself.
                let told = if host_failed {
                    Some((voice_profile::HOST_FAILED, String::new()))
                } else if organization_voice {
                    Some((voice_profile::PROVIDER_FAILED, organization::PROVIDER.into()))
                } else {
                    let code = google_code(&why);
                    let failed =
                        voice_profile::clip_failure(&view, speaker(record), code.as_deref());
                    Some((failed.reason, failed.provider))
                };
                self.unsaid(member, &line, Some(clip), &why, told).await;
            }
        }
        // From here on the clip is found by its line.
        self.held().remove(&clip);
    }
}
