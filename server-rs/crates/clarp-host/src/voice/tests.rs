use std::os::unix::fs::MetadataExt;

use super::preview::{Preview, preview_hit};
use super::profile::{Chosen, chosen, speech_view};
use super::serve::{kind_of, read_from_open};
use crate::fleet::AgentRecord;
use super::*;
use std::io::Read;

fn read_at(path: &FilePath, at: u64, most: usize) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    read_from_open(&file, at, most)
}

#[test]
fn the_preview_store_serves_only_the_opened_regular_file_of_its_owner() {
    let dir = std::env::temp_dir().join(format!("clarp-preview-hit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("clip.mp3");
    std::fs::write(&path, b"original").unwrap();
    let owner = std::fs::metadata(&path).unwrap().uid();
    assert!(preview_hit(&dir, owner).is_none());
    assert!(preview_hit(&path, owner.wrapping_add(1)).is_none());
    let Preview::Cached(mut opened, size) = preview_hit(&path, owner).unwrap() else {
        unreachable!()
    };
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"replacement").unwrap();
    let link = dir.join("link.mp3");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(preview_hit(&link, owner).is_none());
    let mut original = String::new();
    opened.read_to_string(&mut original).unwrap();
    assert_eq!((size, original.as_str()), (8, "original"));
    std::fs::remove_dir_all(dir).unwrap();
}

fn record(persona: &str, voice_id: &str) -> AgentRecord {
    AgentRecord {
        agent_id: "a1".to_string(),
        session: persona.to_lowercase(),
        persona: persona.to_string(),
        voice_id: voice_id.to_string(),
        ..AgentRecord::default()
    }
}

fn file(text: &str) -> Table {
    text.parse().unwrap()
}

/// Who says an agent's line, with these keys.
fn pick(file: &Table, record: &AgentRecord, has_key: &dyn Fn(&str) -> bool) -> Chosen {
    chosen(&speech_view(file, has_key, None), file, speaker(record))
}

fn by(engines: &[(&str, &str)]) -> Chosen {
    let engines = engines.iter();
    Chosen::By(
        engines
            .map(|(provider, voice)| ((*provider).to_string(), (*voice).to_string()))
            .collect(),
    )
}

#[test]
fn the_owner_chooses_who_speaks_and_the_agent_has_its_voice() {
    let all = |_: &str| true;
    let none = |_: &str| false;
    // Gemini for everyone, Cartesia after it: both, each in the persona's voice.
    let owners = file(
        "[tts]\nprovider = \"gemini\"\nfallback = \"cartesia\"\n\
         [gemini_tts]\nbackend = \"vertex\"\n\
         [gemini_tts.voices]\nMaximus = \"voice_api\"\n\
         [gemini_tts.vertex_voices]\nMaximus = \"voice_vertex\"\n\
         [cartesia.voices]\nMaximus = \"c-maximus\"\n",
    );
    let maximus = record("Maximus", "");
    assert_eq!(
        pick(&owners, &maximus, &all),
        by(&[("gemini", "voice_vertex"), ("cartesia", "c-maximus")]),
        "a voice designed at one of Google's doors is the same persona's at the other"
    );
    // The engine whose key is not there is passed over before anything is announced.
    let only_cartesia = |provider: &str| provider == "cartesia";
    assert_eq!(
        pick(&owners, &maximus, &only_cartesia),
        by(&[("cartesia", "c-maximus")])
    );
    assert_eq!(
        pick(&owners, &maximus, &none),
        Chosen::Nobody {
            why: "the gemini api_key is not configured".to_string(),
            reason: voice_profile::NOT_CONFIGURED,
            provider: "gemini".to_string(),
        }
    );
    // An agent nobody gave a voice stays silent without a word.
    let nobody = record("Stranger", "");
    assert_eq!(
        pick(&file("[tts]\nprovider = \"gemini\"\n"), &nobody, &all),
        Chosen::Nobody {
            why: "no gemini voice configured for 'Stranger'".to_string(),
            reason: voice_profile::NO_VOICE,
            provider: "gemini".to_string(),
        }
    );
    // The voice an agent was given itself is the one it speaks in.
    let stored = record("Stranger", "{\"cartesia\": \"c-own\"}");
    assert_eq!(
        pick(&file(""), &stored, &all),
        by(&[("cartesia", "c-own")]),
        "Cartesia unless the owner says otherwise"
    );
    // The owner turned speech off.
    assert_eq!(
        pick(&file("[tts]\nprovider = \"none\"\n"), &maximus, &all),
        Chosen::Silent
    );
    // An engine this Host does not have: the next one speaks, or the apps are told.
    let elsewhere = file(
        "[tts]\nprovider = \"elevenlabs\"\nfallback = \"cartesia\"\n\
         [cartesia.voices]\nMaximus = \"c-maximus\"\n",
    );
    let with_both = record("Maximus", "{\"elevenlabs\": \"e-own\"}");
    assert_eq!(
        pick(&elsewhere, &with_both, &all),
        by(&[("elevenlabs", "e-own"), ("cartesia", "c-maximus")])
    );
    let alone = file("[tts]\nprovider = \"elevenlabs\"\n");
    assert_eq!(
        pick(&alone, &with_both, &all),
        by(&[("elevenlabs", "e-own")])
    );
    // One agent moved to another engine on purpose.
    let moved = file(
        "[tts]\nprovider = \"cartesia\"\n[tts.agents.maximus]\nprovider = \"gemini\"\n\
         gemini_voice = \"Puck\"\n",
    );
    assert_eq!(pick(&moved, &maximus, &all), by(&[("gemini", "Puck")]));
    // One agent whose own entry turns speech off while the Host speaks: it is told so.
    let quiet =
        file("[tts]\nprovider = \"cartesia\"\n[tts.agents.maximus]\nprovider = \"none\"\n");
    assert_eq!(
        pick(&quiet, &maximus, &all),
        Chosen::Nobody {
            why: SPEECH_OFF.to_string(),
            reason: voice_profile::PROVIDER_OFF,
            provider: "none".to_string(),
        }
    );
}

#[test]
fn clips_nobody_will_play_again_are_cleared_away() {
    let dir = std::env::temp_dir().join(format!("clarp-voice-sweep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let now = 1_763_280_000_000_i64;
    let old = now - spoken::KEPT_FOR_MS - 1;
    let names = [
        said::clip_name(Some("maximus"), now - 5_000),
        said::clip_name(Some("maximus"), old),
        said::clip_name(None, now - 1_000),
    ];
    for name in &names {
        std::fs::write(dir.join(name), b"sound").unwrap();
    }
    std::fs::write(dir.join("notes.txt"), b"not a clip").unwrap();
    assert_eq!(newest_clip(&dir), u64::try_from(now - 1_000).unwrap());
    sweep(&dir, now);
    let mut left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    let mut kept = vec![names[0].clone(), names[2].clone(), "notes.txt".to_string()];
    kept.sort();
    assert_eq!(left, kept, "what is no clip is nobody's to clear away");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_part_of_a_file_is_read_where_it_is() {
    let path = std::env::temp_dir().join(format!("clarp-voice-read-{}", std::process::id()));
    std::fs::write(&path, b"0123456789").unwrap();
    assert_eq!(read_at(&path, 0, 4).unwrap(), b"0123");
    assert_eq!(read_at(&path, 8, 4).unwrap(), b"89");
    assert_eq!(read_at(&path, 10, 4).unwrap(), b"");
    assert_eq!(kind_of(&path), "application/octet-stream");
    assert_eq!(kind_of(FilePath::new("1__a.mp3")), "audio/mpeg");
    std::fs::remove_file(&path).unwrap();
}
