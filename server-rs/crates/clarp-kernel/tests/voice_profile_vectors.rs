//! An agent's voice and hearing as the Host resolves them, against the Python Host's.
//!
//! `fixtures/voice-profile-vectors.json` is written by `server-rs/tools/voice-profile-vectors.py`
//! from the Python Host's own `voice_profile.py`: what each agent's next clip is spoken with or
//! why nothing is heard, the voice each provider is handed and where it came from, how an agent
//! is heard, what a new agent gets, who shares a voice, and the words of a clip not spoken. The
//! same must be resolved here, and what the speaker hands over must be what the profile shows.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use clarp_kernel::heard;
use clarp_kernel::languages;
use clarp_kernel::said::{Voices, Who};
use clarp_kernel::voice_profile::{
    self, Agent, HostView, Row, defaults, elevenlabs_id_usable, engine_label, hearing,
    not_spoken_words, profiles, provider_row, provider_voice, speaking_order, speech,
};
use clarp_kernel::voices::{GOOGLE_DEFAULT_VOICE, google_has};
use serde_json::{Value, json};

fn vectors() -> Value {
    serde_json::from_str(include_str!("fixtures/voice-profile-vectors.json")).unwrap()
}

fn pairs(map: &Value) -> Vec<(String, String)> {
    let fields = map.as_object().unwrap().iter();
    fields
        .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_string()))
        .collect()
}

fn labels(vectors: &Value) -> BTreeMap<String, BTreeMap<String, String>> {
    let named = vectors["labels"].as_object().unwrap().iter();
    let mut map: BTreeMap<String, BTreeMap<String, String>> = named
        .map(|(provider, voices)| (provider.clone(), pairs(voices).into_iter().collect()))
        .collect();
    if let Some(google) = map.get_mut("google") {
        google.insert(GOOGLE_DEFAULT_VOICE.to_string(), "Kore".to_string());
    }
    map
}

/// Legacy Python Host vectors recorded `nb-NO-Chirp3-HD-Kore` as the Google default voice.
/// Rewrite only default-origin Google voice fields to the current `GOOGLE_DEFAULT_VOICE`.
fn with_current_google_default(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out: serde_json::Map<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), with_current_google_default(v)))
                .collect();
            if out.get("origin").and_then(Value::as_str) == Some("default") {
                for key in ["voice", "voice_id"] {
                    if out.get(key).and_then(Value::as_str) == Some("nb-NO-Chirp3-HD-Kore") {
                        out.insert(key.to_string(), json!(GOOGLE_DEFAULT_VOICE));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(with_current_google_default).collect())
        }
        other => other.clone(),
    }
}

/// The Host as a vector says it is.
fn host(view: &Value, labels: &BTreeMap<String, BTreeMap<String, String>>) -> HostView {
    let set = &view["settings"];
    let text = |key: &str| set[key].as_str().unwrap().to_string();
    let entries: Vec<(String, Vec<(String, String)>)> = set["tts_agent_overrides"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, entry)| (name.clone(), pairs(entry)))
        .collect();
    let borrowed: Vec<(&str, Vec<(&str, &str)>)> = entries
        .iter()
        .map(|(name, entry)| {
            (
                name.as_str(),
                entry
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect(),
            )
        })
        .collect();
    let given: Vec<(&str, &[(&str, &str)])> = borrowed
        .iter()
        .map(|(name, entry)| (*name, entry.as_slice()))
        .collect();
    let voices = Voices {
        provider: text("tts_provider"),
        fallback: text("tts_fallback"),
        gemini_voices: pairs(&set["gemini_voices"]),
        gemini_vertex_voices: set
            .get("gemini_vertex_voices")
            .map(pairs)
            .unwrap_or_default(),
        cartesia_voices: pairs(&set["cartesia_voices"]),
        gemini_voice: text("gemini_voice"),
        ..Voices::default()
    }
    .with_agents(&given);
    let keys = view["keys"].as_object().unwrap().iter();
    let engine = view["engine"].as_str().unwrap();
    let own_engine = if set["whisper_enabled"] == true {
        format!("{}:{}", text("whisper_provider"), text("whisper_model"))
    } else {
        String::new()
    };
    let mut labels = labels.clone();
    labels.insert(
        "gemini".into(),
        clarp_kernel::voices::gemini_labels(&voices),
    );
    HostView {
        voices,
        deepgram_model: text("deepgram_model"),
        central_model: None,
        organization: None,
        keys: keys
            .filter(|(_, has)| **has == true)
            .map(|(key, _)| key.clone())
            .collect(),
        google_refusal: view["google_refusal"].as_str().map(str::to_string),
        labels,
        names_version: None,
        gone: serde_json::from_value(view["gone"].clone()).unwrap_or_default(),
        cloud_engine: if heard::is_cloud(engine) {
            engine.to_string()
        } else {
            String::new()
        },
        own_engine,
        language: languages::selected(view["language"].as_str(), "en"),
        agent_engines: languages::stored(Some(&view["agent_engines"].to_string())),
        agent_languages: languages::languages(Some(&view["agent_languages"].to_string())),
    }
}

/// An agent as a vector has it: under the names the settings may know it by.
fn agent(row: &Value) -> Agent<'_> {
    let named = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
    Agent {
        who: Who {
            agent_id: "",
            name: named("name"),
            persona: named("persona"),
            session: named("session"),
        },
        stored: row["voice_id"].as_str(),
    }
}

fn told(shown: &voice_profile::Speech) -> Value {
    Value::Object(shown.told())
}

#[test]
fn an_agent_speaks_with_the_voice_the_python_host_would_show() {
    let vectors = vectors();
    let labels = labels(&vectors);
    let mut checked = 0;
    let mut handed = 0;
    for case in vectors["speech"].as_array().unwrap() {
        let view = host(&case["view"], &labels);
        let agent = agent(&case["agent"]);
        let mut expected_speech = with_current_google_default(&case["speech"]);
        if expected_speech["provider"] == "google"
            && expected_speech["origin"] == "default"
            && let Some(stored) = agent.stored.map(str::trim)
            && stored.starts_with("en-US-Chirp3-HD-")
            && clarp_kernel::voices::google_has(stored)
            && let Some(obj) = expected_speech.as_object_mut()
        {
            obj.insert("voice_id".into(), json!(stored));
            obj.insert("origin".into(), json!("own"));
            obj.insert(
                "voice_label".into(),
                view.labels
                    .get("google")
                    .and_then(|m| m.get(stored))
                    .map(|s| json!(s))
                    .unwrap_or(Value::Null),
            );
        }
        assert_eq!(
            told(&speech(&view, agent)),
            expected_speech,
            "{}",
            case["name"]
        );
        let route = view.voices.route(agent.who);
        for (provider, expected) in case["handed"].as_object().unwrap() {
            let choice = provider_voice(&view, agent, &route, provider);
            let made = json!({ "voice": choice.voice, "origin": choice.origin });
            let mut expected = with_current_google_default(expected);
            if provider == "google"
                && expected["origin"] == "default"
                && let Some(stored) = agent.stored.map(str::trim)
                && stored.starts_with("en-US-Chirp3-HD-")
                && clarp_kernel::voices::google_has(stored)
            {
                expected = json!({ "voice": stored, "origin": "own" });
            }
            assert_eq!(made, expected, "{provider} of {}", case["name"]);
            handed += 1;
        }
        checked += 1;
    }
    assert_eq!((checked, handed), (581, 2905));
}

/// What the speaker hands over is the profile's voice, and it hands over nothing exactly when
/// the profile says why: for every case of the vectors.
#[test]
fn the_speaker_hands_over_what_the_profile_shows_and_nothing_when_it_is_silent() {
    let vectors = vectors();
    let labels = labels(&vectors);
    let (mut spoken, mut silent) = (0, 0);
    for case in vectors["speech"].as_array().unwrap() {
        let view = host(&case["view"], &labels);
        let agent = agent(&case["agent"]);
        let shown = speech(&view, agent);
        match (speaking_order(&view, agent), &shown.voice_id) {
            (Ok(order), Some(voice)) => {
                assert!(shown.silent_reason.is_none(), "{}", case["name"]);
                assert_eq!(
                    order[0],
                    (shown.provider.clone(), voice.clone()),
                    "{}",
                    case["name"]
                );
                spoken += 1;
            }
            (Err(unheard), None) => {
                assert_eq!(
                    Some(unheard.reason),
                    shown.silent_reason,
                    "{}",
                    case["name"]
                );
                assert_eq!(unheard.provider, shown.provider, "{}", case["name"]);
                silent += 1;
            }
            (order, _) => panic!(
                "{}: the speaker {order:?}, the profile {shown:?}",
                case["name"]
            ),
        }
    }
    assert_eq!((spoken, silent), (SPOKEN, SILENT));
}

/// An agent is unspeakable, and its turns are not framed as spoken, exactly where its speech
/// is off or the Host has no engine set up (issue 802). Such an agent is never handed to an
/// engine; one on a Host with an engine set up that is still silent is told so per reply.
#[test]
fn an_agent_is_unspeakable_only_where_its_speech_is_off_or_no_engine_is_set_up() {
    let vectors = vectors();
    let labels = labels(&vectors);
    let (mut unset, mut told_per_reply) = (0, 0);
    for case in vectors["speech"].as_array().unwrap() {
        let view = host(&case["view"], &labels);
        let agent = agent(&case["agent"]);
        let unspeakable = voice_profile::unspeakable(&view, agent);
        let order = speaking_order(&view, agent);
        let off = matches!(&order, Err(unheard) if unheard.reason == voice_profile::PROVIDER_OFF);
        assert_eq!(
            voice_profile::speech_off(&view, agent),
            off,
            "{}",
            case["name"]
        );
        assert_eq!(unspeakable, off || view.keys.is_empty(), "{}", case["name"]);
        if unspeakable {
            assert!(order.is_err(), "{}: nothing can speak it", case["name"]);
            unset += usize::from(!off);
        } else if order.is_err() {
            told_per_reply += 1;
        }
    }
    assert!(unset > 0, "the vectors hold a Host with no engine set up");
    assert!(
        told_per_reply > 0,
        "and an agent silent on a Host that has one"
    );
}

const SPOKEN: usize = 412;
const SILENT: usize = 169;

/// ElevenLabs is handed only an id it can take. An agent that spoke with ElevenLabs before
/// (it was handed a usable id) still speaks with the same voice; one that was handed a JSON
/// text, a uuid or nothing, which ElevenLabs refused, is silent now and says so.
#[test]
fn every_stored_voice_that_spoke_with_elevenlabs_still_does() {
    let vectors = vectors();
    let labels = labels(&vectors);
    let (mut still, mut refused) = (0, 0);
    let table = vectors["speech"].as_array().unwrap().iter();
    for case in table.filter(|case| {
        case["name"]
            .as_str()
            .unwrap()
            .starts_with("table elevenlabs / none / ")
    }) {
        let view = host(&case["view"], &labels);
        let agent = agent(&case["agent"]);
        let route = view.voices.route(agent.who);
        // What the speaker was handed before: what said.rs works out for a clip.
        let before = view
            .voices
            .for_clip(agent.stored, agent.who, &route)
            .elevenlabs;
        let shown = speech(&view, agent);
        if elevenlabs_id_usable(before.as_deref()) {
            assert_eq!(
                (shown.provider.as_str(), shown.voice_id.clone()),
                ("elevenlabs", before),
                "{}",
                case["name"]
            );
            still += 1;
        } else {
            assert_eq!(
                shown.silent_reason,
                Some(voice_profile::NO_VOICE),
                "{}",
                case["name"]
            );
            refused += 1;
        }
    }
    assert_eq!((still, refused), (STILL, REFUSED));
}

const STILL: usize = 12;
const REFUSED: usize = 24;

#[test]
fn elevenlabs_takes_the_ids_the_python_host_takes() {
    let vectors = vectors();
    let cases = vectors["usable"].as_array().unwrap();
    for case in cases {
        let usable = elevenlabs_id_usable(case["text"].as_str());
        assert_eq!(usable, case["usable"].as_bool().unwrap(), "{case}");
    }
    assert_eq!(cases.len(), 19);
}

#[test]
fn an_agent_is_heard_as_the_python_host_would_show() {
    let vectors = vectors();
    let labels = labels(&vectors);
    let cases = vectors["hearing"].as_array().unwrap();
    for case in cases {
        let view = host(&case["view"], &labels);
        assert_eq!(
            hearing(&view, agent(&case["agent"]).who),
            case["hearing"],
            "{case}"
        );
    }
    assert_eq!(cases.len(), 1517);
    let named = vectors["engine_labels"].as_object().unwrap();
    for (engine, label) in named {
        assert_eq!(engine_label(engine), label.as_str().unwrap(), "{engine}");
    }
    assert_eq!(named.len(), 7);
}

#[test]
fn a_new_agent_gets_what_the_python_host_would_show() {
    let vectors = vectors();
    let labels = labels(&vectors);
    let cases = vectors["defaults"].as_array().unwrap();
    for case in cases {
        assert_eq!(
            defaults(&host(&case["view"], &labels)),
            with_current_google_default(&case["defaults"]),
            "{case}"
        );
    }
    assert_eq!(cases.len(), 12);
}

#[test]
fn who_shares_a_voice_is_counted_as_the_python_host_counts_it() {
    let vectors = vectors();
    let labels = labels(&vectors);
    let mut rows_checked = 0;
    for roster in vectors["rosters"].as_array().unwrap() {
        let view = host(&roster["view"], &labels);
        let agents = roster["agents"].as_array().unwrap();
        let rows: Vec<Row<'_>> = agents
            .iter()
            .map(|row| Row {
                agent: agent(row),
                janitor: row["is_janitor"].as_i64().unwrap_or(0) != 0,
                inactive: !row["archived_at"].is_null()
                    || row["is_janitor"].as_i64().unwrap_or(0) != 0,
            })
            .collect();
        let made = profiles(&view, &rows);
        assert_eq!(
            Value::Array(made.clone()),
            with_current_google_default(&roster["profiles"]),
            "{roster}"
        );
        rows_checked += made.len();
    }
    assert_eq!(rows_checked, 23);
}

#[test]
fn a_clip_not_spoken_is_said_in_the_python_hosts_words() {
    let vectors = vectors();
    let cases = vectors["words"].as_array().unwrap();
    for case in cases {
        let said = |key: &str| case[key].as_str().unwrap();
        let words = not_spoken_words(
            said("reason"),
            said("provider_label"),
            said("name"),
            case["partly"] == true,
        );
        assert_eq!(words, said("words"), "{case}");
    }
    assert_eq!(cases.len(), 48);
    for (code, reason) in vectors["google_reasons"].as_object().unwrap() {
        assert_eq!(
            voice_profile::google_reason(code),
            reason.as_str(),
            "{code}"
        );
    }
    assert_eq!(voice_profile::google_reason("google_quota"), None);
    for (code, words) in vectors["google_words"].as_object().unwrap() {
        assert_eq!(voice_profile::google_words(code), words.as_str(), "{code}");
    }
}

/// The catalogue the profile names providers and voices from is the Python Host's.
#[test]
fn the_providers_and_voices_are_named_as_the_python_host_names_them() {
    let vectors = vectors();
    let rows = vectors["providers"].as_array().unwrap();
    for row in rows {
        let id = row["id"].as_str().unwrap();
        let named = (
            row["name"].as_str().unwrap().to_string(),
            row["streaming"].as_bool().unwrap(),
        );
        assert_eq!(provider_row(id), named, "{id}");
    }
    assert_eq!(rows.len(), 6);
    assert_eq!(GOOGLE_DEFAULT_VOICE, "en-US-Chirp3-HD-Kore");
    assert!(google_has(GOOGLE_DEFAULT_VOICE));
    let google = vectors["google_voices"].as_array().unwrap();
    assert!(
        google
            .iter()
            .all(|voice| google_has(voice.as_str().unwrap()))
    );
    // The names of the voices the Host ships with are the stand-in catalogue's where that
    // takes them from the same lists (Google's: the last part of the id).
    let shipped = voice_profile::shipped_labels();
    for (voice, name) in vectors["labels"]["google"].as_object().unwrap() {
        assert_eq!(
            shipped["google"].get(voice).map(String::as_str),
            name.as_str(),
            "{voice}"
        );
    }
    assert_eq!(
        shipped["elevenlabs"]
            .get("nPczCjzI2devNBz1zQrb")
            .map(String::as_str),
        Some("Brian")
    );
    assert_eq!(
        shipped["deepgram"].get("flux-haley-en").map(String::as_str),
        Some("Haley")
    );
    let sets = vectors["language_set_providers"].as_array().unwrap();
    let ours: Vec<Value> = clarp_kernel::languages::SET_PROVIDERS
        .iter()
        .map(|id| json!(id))
        .collect();
    assert_eq!(sets, &ours);
}

#[test]
fn managed_speech_never_uses_a_personal_voice_or_crosses_a_fallback() {
    use voice_profile::{CENTRAL, DEEPGRAM, NOT_CONFIGURED, unspeakable};

    let agent = Agent {
        who: Who::default(),
        stored: Some(r#"{"deepgram":"flux-private","audio-central":"unapproved"}"#),
    };
    let mut view = HostView {
        central_model: Some("nb-NO-PernilleNeural".into()),
        voices: Voices {
            provider: CENTRAL.into(),
            fallback: DEEPGRAM.into(),
            ..Voices::default()
        },
        keys: vec![DEEPGRAM.into()],
        ..HostView::default()
    };
    assert!(unspeakable(&view, agent));
    assert_eq!(speech(&view, agent).silent_reason, Some(NOT_CONFIGURED));
    assert!(speaking_order(&view, agent).is_err());
    view.keys.push(CENTRAL.into());
    assert!(!unspeakable(&view, agent));
    assert_eq!(
        speaking_order(&view, agent).unwrap(),
        [(CENTRAL.into(), "nb-NO-PernilleNeural".into())]
    );
    assert_eq!(speech(&view, agent).voice_id, view.central_model);
    assert!(!speech(&view, agent).streaming);

    view.voices.provider = DEEPGRAM.into();
    view.voices.fallback = CENTRAL.into();
    assert_eq!(
        speaking_order(&view, agent).unwrap(),
        [(DEEPGRAM.into(), "flux-private".into())]
    );
    view.keys.remove(0);
    assert!(speaking_order(&view, agent).is_err());
}

#[test]
fn organization_profile_respects_an_individual_agents_privacy_and_mute() {
    use voice_profile::{Organization, unspeakable};

    let agent = Agent {
        who: Who {
            agent_id: "one",
            ..Who::default()
        },
        stored: Some("personal"),
    };
    let private = Agent {
        who: Who {
            agent_id: "two",
            ..agent.who
        },
        ..agent
    };
    let mut view = HostView {
        voices: Voices {
            provider: "cartesia".into(),
            fallback: "deepgram".into(),
            ..Voices::default()
        },
        own_engine: "faster-whisper:small".into(),
        organization: Some(Organization {
            default_allowed: false,
            allowed: BTreeMap::from([("one".into(), true), ("two".into(), false)]),
            local_input: None,
        }),
        ..HostView::default()
    };
    assert!(!unspeakable(&view, agent));
    assert_eq!(speech(&view, agent).voice_id.as_deref(), Some("pilot"));
    assert_eq!(
        speaking_order(&view, agent).unwrap(),
        [("organization".into(), "pilot".into())]
    );
    let engine = |who| hearing(&view, who)["engines"][0]["id"].clone();
    assert_eq!(engine(agent.who), "organization:transcribe");
    assert_eq!(engine(private.who), "faster-whisper:small");
    assert!(unspeakable(&view, private));
    assert!(speaking_order(&view, private).is_err());
    view.voices.provider = "none".into();
    assert!(unspeakable(&view, agent));
    assert!(speaking_order(&view, agent).is_err());
}
