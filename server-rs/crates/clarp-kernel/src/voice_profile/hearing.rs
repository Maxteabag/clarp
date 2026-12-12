//! The upload engine and language settings shown in the agent profile.
use super::{DEFAULT, HostView, ORGANIZATION_ENGINE, OWN, Who};
use crate::{heard, languages};
use serde_json::{Value, json};

pub fn local_input(name: &str) -> bool {
    name == "local" || heard::inventory::is_local_model(name)
}

/// What an engine is called on a screen: the contract's name for a cloud engine, the
/// catalogue's for a model of the Host's own, else its id.
pub fn engine_label(id: &str) -> String {
    if id == ORGANIZATION_ENGINE {
        return "Organization speech".into();
    }
    if let Some((_, model)) = heard::cloud_model(id) {
        return model.name.to_string();
    }
    let listed = heard::inventory::CATALOG
        .iter()
        .find(|model| model.id() == id);
    listed.map_or_else(|| id.to_string(), |model| model.name().to_string())
}

fn engine_row(id: &str) -> Value {
    let (provider, model) = id.split_once(':').unwrap_or((id, ""));
    json!({ "id": id, "provider": provider, "model": model, "label": engine_label(id) })
}

fn codes(set: &str) -> Vec<String> {
    set.split(',')
        .filter(|code| !code.is_empty())
        .map(str::to_string)
        .collect()
}

/// The engines a recording for this agent is tried with, in order, and the languages the
/// first one is handed, as a clip the phone sends without a model of its own is planned.
pub fn hearing(view: &HostView, who: Who<'_>) -> Value {
    let own_engines = languages::of_agent(&view.agent_engines, who)
        .map(languages::engines)
        .unwrap_or_default();
    let plan = if let Some(org) = &view.organization {
        let local = own_engines
            .first()
            .filter(|name| local_input(name))
            .or(org.local_input.as_ref());
        let model = match local {
            Some(name) if name != "local" => name.as_str(),
            None if org.allows(who) => ORGANIZATION_ENGINE,
            _ => &view.own_engine,
        };
        heard::plan(model, &[], "", "", false)
    } else {
        heard::plan("", &own_engines, &view.cloud_engine, "", false)
    };
    let own_language = languages::of_agent(&view.agent_languages, who);
    let set = own_language.unwrap_or(&view.language);
    let engines: Vec<&str> = plan
        .chat_order(Some(&view.own_engine))
        .0
        .into_iter()
        .enumerate()
        .map(|(place, engine)| {
            if place == 0 && engine.is_empty() {
                view.own_engine.as_str()
            } else {
                engine
            }
        })
        .filter(|engine| !engine.is_empty())
        .collect();
    let engine_origin = if own_engines.is_empty() { DEFAULT } else { OWN };
    let mut language_origin = if own_language.is_some() { OWN } else { DEFAULT };
    let mut spoken = codes(set);
    let first = engines.first().copied().unwrap_or("");
    if first == ORGANIZATION_ENGINE {
        // Language detection happens centrally from the raw audio.
        spoken.clear();
        language_origin = DEFAULT;
    } else if !first.is_empty() && !heard::is_cloud(first) {
        // A local model's language is fixed when it loads: English for a .en model, found
        // by the model otherwise; the agent's is not used.
        spoken = if first.ends_with(".en") {
            vec!["en".into()]
        } else {
            Vec::new()
        };
        language_origin = DEFAULT;
    } else if heard::provider_of(first) == "elevenlabs" && spoken.len() > 1 {
        // Scribe is handed no language for a set: it finds it itself.
        spoken = Vec::new();
    }
    let device_may_override = view.organization.is_none() && engine_origin == DEFAULT;
    // What a hosted engine chosen on the phone is handed for this agent.
    let device_cloud = device_may_override.then(|| codes(set));
    json!({
        "engines": engines.iter().map(|engine| engine_row(engine)).collect::<Vec<_>>(),
        "engine_origin": engine_origin,
        "device_may_override": device_may_override,
        "device_cloud_languages": device_cloud,
        "languages": spoken,
        "language_origin": language_origin,
        "configured_languages": codes(set),
    })
}
