use super::*;

/// The Python Host's own answers (`server-rs/tools/catalog-vectors.py`).
fn vectors() -> Value {
    let written = include_str!("../../clarp-kernel/tests/fixtures/catalog-vectors.json");
    serde_json::from_str(written).unwrap()
}

#[test]
fn the_catalogue_of_voices_is_the_python_hosts() {
    let vectors = vectors();
    let cases = vectors["cases"].as_array().unwrap();
    assert!(cases.len() >= 7);
    for case in cases {
        let owners: Table = case["config"].as_str().unwrap().parse().unwrap();
        // An agent has a name, a persona, both or neither; one that is nothing has none.
        let fleet = case["agents"].as_object().unwrap();
        let text = |agent: &Value, name: &str| agent[name].as_str().unwrap_or("").to_string();
        let held: Vec<(String, String, String, String)> = fleet
            .iter()
            .map(|(session, agent)| {
                let (name, persona) = (text(agent, "name"), text(agent, "persona"));
                (session.clone(), name, persona, text(agent, "voice_id"))
            })
            .collect();
        let agents: Vec<Agent<'_>> = held
            .iter()
            .map(|(session, name, persona, voice_id)| Agent {
                session,
                name,
                persona,
                voice_id,
            })
            .collect();
        // The keys a config has, as the Python Host finds them.
        let has_key = |provider: &str| {
            let section = match provider {
                "gemini" => "gemini_tts",
                other => other,
            };
            owner::text_at(&owners, &[section, "api_key"]).is_some()
        };
        // Cartesia's list is fetched with its key: without one there is none.
        let live = case["cartesia_live"].as_array().unwrap();
        let live: &[Value] = if has_key("cartesia") { live } else { &[] };
        let current = case["session"].as_str().unwrap();
        let ours = told(&owners, &agents, current, &has_key, live);
        assert_eq!(ours, case["answer"], "{}", case["name"]);
        // And the engines as the old settings screen reads them.
        assert_eq!(
            engines(&owners, &has_key),
            case["engines"],
            "the engines of {}",
            case["name"]
        );
    }
}

#[test]
fn configured_builtin_engines_are_available_in_the_catalogue() {
    let vectors = vectors();
    let chosen = vectors["cases"].as_array().unwrap().iter();
    let case = chosen
        .clone()
        .find(|case| case["name"] == "an engine nobody has is chosen")
        .unwrap();
    // The Python Host with keys for everything: every engine could be used.
    let mut all = case["answer"].clone();
    for row in all["providers"].as_array_mut().unwrap() {
        row["available"] = json!(true);
    }
    let ours = here(all);
    let usable: Vec<&str> = ours["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["available"] == true)
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        usable,
        ["cartesia", "elevenlabs", "gemini", "deepgram", "google"]
    );
    // ElevenLabs was chosen, with Deepgram as its fallback.
    assert_eq!(ours["voice_available"], true);
}

/// The same catalogue as this Host tells it: an engine it has not built cannot be used
/// here, and whether there is a voice at all is counted again.
fn here(catalogue: Value) -> Value {
    clarp_voice::catalog::project_host_catalog(catalogue, &BUILT, None)
}
