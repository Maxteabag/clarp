use super::*;

#[test]
fn a_file_that_is_there_and_cannot_be_used_is_told_apart_from_none() {
    let dir =
        std::env::temp_dir().join(format!("clarp-owner-unreadable-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let named = |name: &str| OwnerFile::new(Some(dir.join(name)));
    assert_eq!(OwnerFile::new(None).unreadable(), None, "none named");
    assert_eq!(named("absent.toml").unreadable(), None, "not there");
    std::fs::write(dir.join("good.toml"), "[tts]\nprovider = 'cartesia'\n").unwrap();
    assert_eq!(named("good.toml").unreadable(), None, "it reads");
    std::fs::write(dir.join("half.toml"), "[tts\nprovider = ").unwrap();
    let half = named("half.toml").unreadable().unwrap();
    assert!(half.contains("not TOML"), "{half}");
    // A folder where the file should be cannot be read as one.
    std::fs::create_dir_all(dir.join("folder.toml")).unwrap();
    assert!(named("folder.toml").unreadable().is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

const FILE: &str = r#"
# The Python Host's own file, as much of it as matters here.
[server]
port = 7682
api_key = "the server's, which is another"

[elevenlabs]  # speech
model = 'eleven_v3'
api_key = "sk_\"quoted\"\\ and \u00e9"   # the key
speed = 1.1

[tts]
provider = " Gemini "
fallback = "cartesia"

[tts.agents.Ingrid]
provider = "gemini"
gemini_voice = "Charon"

[tts.agents."Name With Space"]
cartesia_voice = "ca-1"

[gemini_tts]
vertex_api_key = "vertex-key"
voices = { Maximus = "Charon", "Ünï" = "Aoede", odd = 7 }

[gemini_tts.vertex_voices]
Maximus = "Charon-v"

[cartesia]
api_key = """
several lines are a text too
"""

[whisper]
model = "small.en"
enabled = true
"#;

#[test]
fn a_text_is_read_where_it_is_in_the_owners_file() {
    let file: Table = FILE.parse().unwrap();
    assert_eq!(
        text_at(&file, &["elevenlabs", "api_key"]).as_deref(),
        Some("sk_\"quoted\"\\ and \u{e9}")
    );
    assert_eq!(
        text_at(&file, &["elevenlabs", "model"]).as_deref(),
        Some("eleven_v3")
    );
    assert_eq!(
        text_at(&file, &["tts", "provider"]).as_deref(),
        Some("Gemini")
    );
    assert_eq!(
        text_at(&file, &["tts", "agents", "Ingrid", "gemini_voice"]).as_deref(),
        Some("Charon")
    );
    assert_eq!(
        text_at(
            &file,
            &["tts", "agents", "Name With Space", "cartesia_voice"]
        )
        .as_deref(),
        Some("ca-1")
    );
    assert_eq!(
        text_at(&file, &["whisper", "model"]).as_deref(),
        Some("small.en")
    );
    assert_eq!(
        text_at(&file, &["cartesia", "api_key"]).as_deref(),
        Some("several lines are a text too")
    );
    // What is no text is none: a number, a truth, a table, what is not there.
    assert_eq!(text_at(&file, &["elevenlabs", "speed"]), None);
    assert_eq!(text_at(&file, &["whisper", "enabled"]), None);
    assert_eq!(text_at(&file, &["tts", "agents"]), None);
    assert_eq!(text_at(&file, &["deepgram", "api_key"]), None);
    assert_eq!(text_at(&file, &["server", "port", "deeper"]), None);
    assert_eq!(text_at(&file, &[]), None);
    // A table of names and texts, in the owner's order, written either way.
    assert_eq!(
        texts_at(&file, &["gemini_tts", "voices"]),
        [
            ("Maximus".to_string(), "Charon".to_string()),
            ("Ünï".to_string(), "Aoede".to_string())
        ]
    );
    assert_eq!(
        texts_at(&file, &["gemini_tts", "vertex_voices"]),
        [("Maximus".to_string(), "Charon-v".to_string())]
    );
    assert!(texts_at(&file, &["nowhere", "voices"]).is_empty());
}

#[test]
fn the_owners_choices_of_speech_out_are_read_as_the_python_host_reads_them() {
    use clarp_kernel::said::Who;

    let file: Table = FILE.parse().unwrap();
    let chosen = voices(&file);
    assert_eq!(
        (chosen.provider.as_str(), chosen.fallback.as_str()),
        ("gemini", "cartesia")
    );
    assert_eq!(
        chosen.gemini_voice, "Kore",
        "the voice for all, unless the owner names one"
    );
    // An agent's own entry, whatever letters its name is written in.
    let ingrid = Who {
        agent_id: "",
        name: "",
        persona: "INGRID",
        session: "ingrid-1",
    };
    let route = chosen.route(ingrid);
    assert_eq!(
        (
            route.provider.as_str(),
            route.voice.as_deref(),
            route.fallback.as_str()
        ),
        ("gemini", Some("Charon"), "cartesia")
    );
    let spaced = Who {
        agent_id: "",
        name: "Name With Space",
        ..Who::default()
    };
    assert_eq!(
        chosen.entry_for(spaced),
        [("cartesia_voice".to_string(), "ca-1".to_string())]
    );
    // The voices of his personas behind each of Google's doors; what is no text is none.
    assert_eq!(chosen.gemini_voice_for("maximus"), Some("Charon"));
    assert_eq!(chosen.gemini_voice_for("odd"), None);
    assert_eq!(chosen.gemini_voice_at("Charon", true), "Charon-v");
    assert_eq!(chosen.gemini_voice_at("Charon", false), "Charon");
    // Cartesia's voices the Python Host ships with are there without a word of his.
    assert!(chosen.cartesia_voice_for("Rachel").is_some());
    assert_eq!(
        gemini(&file),
        GeminiChoice {
            model: "gemini-3.8-flash-tts".to_string(),
            vertex: false
        }
    );
    assert_eq!(cartesia_model(&file), "sonic-3.5");

    // A file that says nothing of speech: Cartesia, and nobody after it.
    let silent: Table = "[server]\nport = 1\n".parse().unwrap();
    let chosen = voices(&silent);
    assert_eq!(
        (chosen.provider.as_str(), chosen.fallback.as_str()),
        ("cartesia", "none")
    );
    assert!(chosen.agents.is_empty() && chosen.gemini_voices.is_empty());
    let other: Table = "[gemini_tts]\nbackend = \" Vertex \"\nmodel = \"m2\"\nvoice = \"Puck\"\n[cartesia]\nmodel = \"sonic-9\"\n[cartesia.voices]\nMaximus = \"ca-max\"\n"
        .parse()
        .unwrap();
    assert_eq!(
        gemini(&other),
        GeminiChoice {
            model: "m2".to_string(),
            vertex: true
        }
    );
    assert_eq!(cartesia_model(&other), "sonic-9");
    let chosen = voices(&other);
    assert_eq!(chosen.gemini_voice, "Puck");
    assert_eq!(chosen.cartesia_voice_for("Maximus"), Some("ca-max"));
}

#[test]
fn a_key_is_read_from_the_file_each_time_it_is_needed() {
    let dir = std::env::temp_dir().join(format!("clarp-owner-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, FILE).unwrap();
    let file = OwnerFile::new(Some(path.clone()));
    assert_eq!(file.key("vertex").as_deref(), Some("vertex-key"));
    assert_eq!(
        file.key("cartesia").as_deref(),
        Some("several lines are a text too")
    );
    assert_eq!(
        file.key("nobody"),
        None,
        "a provider this Host does not know"
    );
    // The owner changes a key: what is read next is the new one.
    std::fs::write(&path, "[elevenlabs]\napi_key = \"changed\"\n").unwrap();
    assert_eq!(file.key("elevenlabs").as_deref(), Some("changed"));
    // A file that is no TOML says nothing, and neither does none at all.
    std::fs::write(&path, "[elevenlabs\napi_key = ").unwrap();
    assert!(file.read().is_none());
    assert!(OwnerFile::new(None).read().is_none());
    assert!(
        OwnerFile::new(Some(dir.join("not-there.toml")))
            .read()
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The owner's list of who may answer in his place, read from files of every shape as the
/// Python Host's `config.load` reads it (`decision-on-behalf-vectors.json`).
#[test]
fn the_sessions_that_answer_in_the_owners_place_are_read_as_the_python_host_reads_them() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../clarp-kernel/tests/fixtures/decision-on-behalf-vectors.json"
    ))
    .unwrap();
    let files = vectors["files"].as_array().unwrap();
    for file in files {
        let text = file["toml"].as_str().unwrap();
        let read: Table = text.parse().unwrap();
        let theirs: Vec<String> = file["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session.as_str().unwrap().to_string())
            .collect();
        assert_eq!(on_behalf_sessions(&read), theirs, "{}", file["what"]);
    }
    assert_eq!(files.len(), 9);
}

#[test]
fn gemini_key_reads_toml_sections_and_gemini_api_yaml_fallback() {
    let with_gemini: Table = "[gemini]\napi_key = \"gem-main\"\n[gemini_tts]\napi_key = \"gem-tts\"\n"
        .parse()
        .unwrap();
    assert_eq!(
        OwnerFile::key_from(Some(&with_gemini), "gemini").as_deref(),
        Some("gem-main")
    );
    let only_tts: Table = "[gemini_tts]\napi_key = \"gem-tts\"\n".parse().unwrap();
    assert_eq!(
        OwnerFile::key_from(Some(&only_tts), "gemini").as_deref(),
        Some("gem-tts")
    );

    let dir = std::env::temp_dir().join(format!("clarp-gemini-yaml-{}", std::process::id()));
    let cfg_dir = dir.join(".config/gemini-api");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.yaml");

    std::fs::write(
        &cfg_path,
        "# comment\nno_keyring: \"true\"\napi_key: \"AIza-quoted-key\"\n",
    )
    .unwrap();
    assert_eq!(
        gemini_api_config_key(&dir).as_deref(),
        Some("AIza-quoted-key")
    );

    std::fs::write(&cfg_path, "api_key: 'AIza-single' # trailing\n").unwrap();
    assert_eq!(gemini_api_config_key(&dir).as_deref(), Some("AIza-single"));

    std::fs::write(&cfg_path, "api_key: AIza-plain # inline comment\n").unwrap();
    assert_eq!(gemini_api_config_key(&dir).as_deref(), Some("AIza-plain"));

    std::fs::write(&cfg_path, "nested:\n  api_key: ignored\napi_key: null\n").unwrap();
    assert_eq!(gemini_api_config_key(&dir), None);

    let _ = std::fs::remove_dir_all(&dir);
}
