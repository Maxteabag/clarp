//! Voice selection and host speech profile resolution.

use clarp_kernel::cartesia_language::Language;
use clarp_kernel::python;
use clarp_kernel::said::{self, Who};
use clarp_kernel::voice_profile;
use toml::Table;

use super::{BUILT, Mouth, SPEECH_OFF};
use crate::fleet::{AgentRecord, Directory};
use crate::owner;

/// Google's own code for a failure, when an engine's error begins with one.
pub(super) fn google_code(why: &str) -> Option<String> {
    let code = why.split(':').next().unwrap_or("").trim().to_lowercase();
    let known = voice_profile::google_words(&code).is_some()
        || voice_profile::google_reason(&code).is_some();
    known.then_some(code)
}

/// The voice the one resolver hands `provider` for this agent (`voice_profile::provider_voice`),
/// as the door the owner's file names for Gemini knows it.
pub(super) fn resolved_voice(
    file: &Table,
    voices: &said::Voices,
    who: Who<'_>,
    stored: Option<&str>,
    route: &said::Route,
    provider: &str,
) -> Option<String> {
    let view = voice_profile::HostView {
        voices: voices.clone(),
        ..speech_view(file, &|_| true, None)
    };
    let agent = voice_profile::Agent { who, stored };
    let voice = voice_profile::provider_voice(&view, agent, route, provider).voice;
    let voice = voice.filter(|voice| !voice.is_empty())?;
    if provider == said::GEMINI {
        return Some(voices.gemini_voice_at(&voice, owner::gemini(file).vertex));
    }
    Some(voice)
}

/// Who says a line, as the owner's file and the agent decide it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Chosen {
    /// The owner turned speech off: nothing is said, and nobody is told.
    Silent,
    /// Nothing on this Host can say it, for the reason the agent's profile shows
    /// (`clarp_kernel::voice_profile`), with the provider that would have said it.
    Nobody {
        why: String,
        reason: &'static str,
        provider: String,
    },
    /// These engines, tried in this order, each with the voice it speaks in.
    By(Vec<(String, String)>),
}

pub(super) fn speech_view_with(
    file: &Table,
    voices: said::Voices,
    has_key: &dyn Fn(&str) -> bool,
    google_refusal: Option<&str>,
) -> voice_profile::HostView {
    voice_profile::HostView {
        voices,
        deepgram_model: owner::text_at(file, &["deepgram", "model"])
            .unwrap_or_else(|| "flux-haley-en".into()),
        keys: BUILT
            .iter()
            .filter(|provider| has_key(provider))
            .map(|provider| (*provider).to_string())
            .collect(),
        google_refusal: google_refusal.map(str::to_string),
        ..voice_profile::HostView::default()
    }
}

/// The voices the owner's file and the agent give each engine, and which engines can speak:
/// what the speaker and the profile both resolve from. Read now: nothing of it is kept.
pub(crate) fn speech_view(
    file: &Table,
    has_key: &dyn Fn(&str) -> bool,
    google_refusal: Option<&str>,
) -> voice_profile::HostView {
    speech_view_with(file, owner::voices(file), has_key, google_refusal)
}

/// An agent as the resolver needs it.
pub(crate) fn speaker(record: &AgentRecord) -> voice_profile::Agent<'_> {
    voice_profile::Agent {
        who: Who {
            agent_id: &record.agent_id,
            name: &record.persona,
            persona: &record.persona,
            session: &record.session,
        },
        stored: Some(record.voice_id.as_str()).filter(|voice| !voice.is_empty()),
    }
}

/// Which engines say an agent's line, and in which voices: what the one resolver hands
/// each engine the owner chose for it and the one he chose to be tried after it, each that
/// can say it. A voice of Gemini's goes through the door the owner's file names for it.
pub(super) fn chosen(view: &voice_profile::HostView, file: &Table, agent: voice_profile::Agent<'_>) -> Chosen {
    match voice_profile::speaking_order(view, agent) {
        Ok(by) => {
            let vertex = owner::gemini(file).vertex;
            let at_door = |(provider, voice): (String, String)| {
                let voice = if provider == said::GEMINI {
                    view.voices.gemini_voice_at(&voice, vertex)
                } else {
                    voice
                };
                (provider, voice)
            };
            Chosen::By(by.into_iter().map(at_door).collect())
        }
        // The owner turned speech off for the Host: nothing is said, and nobody is told. An
        // agent whose own entry turns it off while the Host speaks is told so.
        Err(unheard) if unheard.provider == "none" && view.voices.provider == "none" => {
            Chosen::Silent
        }
        Err(unheard) => {
            let persona = python::text(agent.who.persona);
            let provider = unheard.provider;
            let why = match unheard.reason {
                voice_profile::PROVIDER_OFF => SPEECH_OFF.to_string(),
                voice_profile::NOT_CONFIGURED if !BUILT.contains(&provider.as_str()) => {
                    format!("the engine {provider} is not built into this Host")
                }
                voice_profile::NOT_CONFIGURED => {
                    format!("the {provider} api_key is not configured")
                }
                _ => format!("no {provider} voice configured for {persona}"),
            };
            Chosen::Nobody {
                why,
                reason: unheard.reason,
                provider,
            }
        }
    }
}

pub(super) fn eleven_model(file: &Table) -> String {
    owner::text_at(file, &["elevenlabs", "model"]).unwrap_or_else(|| "eleven_flash_v2_5".into())
}

/// The configured primary voice, before checking credentials or constructing a speaker.
/// Google and Deepgram select the model through the engine's voice name.
pub(crate) fn phrase_voices(
    mouth: &Mouth,
    directory: &Directory,
    file: &Table,
    record: &AgentRecord,
) -> Vec<(clarp_kernel::router::phrases::Voice, bool, Option<Language>)> {
    let voices = owner::voices(file);
    let who = Who {
        agent_id: &record.agent_id,
        name: &record.persona,
        persona: &record.persona,
        session: &record.session,
    };
    let route = voices.route(who);
    if route.provider == "none" {
        return Vec::new();
    }
    let stored = Some(record.voice_id.as_str()).filter(|voice| !voice.is_empty());
    [(&route.provider, true), (&route.fallback, false)]
        .into_iter()
        .filter_map(|(provider, primary)| {
            let voice = resolved_voice(file, &voices, who, stored, &route, provider)?;
            let model = match provider.as_str() {
                said::CARTESIA => owner::cartesia_model(file),
                said::GEMINI => owner::gemini(file).model,
                said::ELEVENLABS => eleven_model(file),
                "deepgram" | "google" => voice.clone(),
                _ => return None,
            };
            let cartesia = (provider == said::CARTESIA)
                .then(|| mouth.cartesia_language(directory, who, &model));
            Some((
                clarp_kernel::router::phrases::Voice {
                    provider: provider.clone(),
                    voice,
                    model,
                    language: cartesia.as_ref().map(|language| language.code.to_string()),
                },
                primary,
                cartesia,
            ))
        })
        .collect()
}

/// The name of the key an engine needs, as the owner's file is asked for it.
pub(super) fn key_of(provider: &str, file: &Table) -> &'static str {
    match provider {
        said::CARTESIA => "cartesia",
        "deepgram" => "deepgram",
        said::ELEVENLABS => "elevenlabs",
        said::GEMINI if owner::gemini(file).vertex => "vertex",
        said::GEMINI => "gemini",
        _ => "",
    }
}
