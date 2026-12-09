#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

/// A folder of a test's own, with a folder of profiles in it.
fn scratch(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("clarp-live-{name}-{}", ids::hex(6)));
    let profiles = root.join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    (root, profiles)
}

/// A profile that takes the calls of one agent, in a folder of its name.
fn profile(folder: &std::path::Path, name: &str, session: &str) {
    std::fs::create_dir_all(folder).unwrap();
    let held = json!({
        "profile_id": name, "agent_session": session, "user_call_default": "live",
        "user_call_opening": "Hei, det er Theo.",
    });
    std::fs::write(folder.join("profile.json"), held.to_string()).unwrap();
    std::fs::write(folder.join("PERSONA.md"), "You guard the pumps.\n").unwrap();
}

#[test]
fn a_profile_is_read_from_its_own_folder_and_no_link_leads_out_of_it() {
    let (root, profiles) = scratch("files");
    profile(&profiles.join("pump-guard"), "pump-guard", "theo-97e5");
    // Beside the profiles: what is no profile's to read, and a folder that is none of
    // theirs with a file like a profile's in it.
    std::fs::write(root.join("secret.md"), "not for a voice\n").unwrap();
    profile(&root.join("outside"), "outside", "mike-86db");
    let own = profiles.join("pump-guard");
    std::os::unix::fs::symlink(root.join("secret.md"), own.join("OUT.md")).unwrap();
    std::os::unix::fs::symlink(own.join("PERSONA.md"), own.join("SAME.md")).unwrap();
    let shelf = Shelf::at(profiles, None);
    let persona = Some(b"You guard the pumps.\n".to_vec());
    assert_eq!(shelf.file("pump-guard", "PERSONA.md"), persona);
    // A link that stays in the profile is the file it leads to; one that leaves is none.
    assert_eq!(shelf.file("pump-guard", "SAME.md"), persona);
    assert_eq!(shelf.file("pump-guard", "OUT.md"), None);
    assert_eq!(shelf.file("pump-guard", "../../secret.md"), None);
    assert_eq!(shelf.file("pump-guard", "GONE.md"), None);
    // What is no name of a profile is no folder to look into, whatever is there.
    assert!(shelf.profile("pump-guard").is_some());
    assert!(root.join("profiles/../outside/profile.json").exists());
    assert_eq!(shelf.profile("../outside"), None);
    assert_eq!(shelf.file("../outside", "PERSONA.md"), None);
    assert_eq!(shelf.profile("none-such"), None);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_agents_that_take_calls_are_found_among_the_folders_and_a_link_is_none() {
    let (root, profiles) = scratch("taking");
    // No folder of profiles at all: nobody takes a call, and that is certain.
    let nobody = Shelf::at(root.join("none"), None);
    assert_eq!(nobody.takes_calls("theo-97e5"), Ok(None));
    profile(&profiles.join("pump-guard"), "pump-guard", "theo-97e5");
    let shelf = Shelf::at(profiles.clone(), None);
    assert_eq!(
        shelf.takes_calls("theo-97e5"),
        Ok(Some("pump-guard".to_string()))
    );
    assert_eq!(shelf.takes_calls("mike-86db"), Ok(None));
    // Who takes calls is to be kept, once it is known.
    assert_eq!(shelf.to_keep(), Some(r#"["theo-97e5"]"#.to_string()));
    // A link to a folder is no folder of the profiles: the profile behind it takes no
    // call, and while it is there not all of the folder is known, so that no call is
    // placed on what was found.
    profile(&root.join("elsewhere"), "mike-desk", "mike-86db");
    std::os::unix::fs::symlink(root.join("elsewhere"), profiles.join("mike-desk")).unwrap();
    let shelf = Shelf::at(profiles, Some(r#"["theo-97e5"]"#.to_string()));
    let found = shelf.taking(false).takes.unwrap();
    let taken: Vec<(&str, Option<&str>)> = found
        .iter()
        .map(|(session, profile)| (session.as_str(), profile.as_deref()))
        .collect();
    assert_eq!(taken, [("theo-97e5", Some("pump-guard"))]);
    assert_eq!(shelf.takes_calls("theo-97e5").unwrap_err().status, 409);
    std::fs::remove_dir_all(root).unwrap();

    // A profile with no opening for a call of the user's offers no Live call, whatever its
    // default (issue 216, Rust contract 151).
    let (root, profiles) = scratch("no-opening");
    let folder = profiles.join("quiet-desk");
    std::fs::create_dir_all(&folder).unwrap();
    let held = json!({
        "profile_id": "quiet-desk", "agent_session": "theo-97e5", "user_call_default": "live",
    });
    std::fs::write(folder.join("profile.json"), held.to_string()).unwrap();
    let shelf = Shelf::at(profiles, None);
    assert_eq!(shelf.takes_calls("theo-97e5"), Ok(None));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn fast_audio_frame_helpers_match_kernel_wire_format_and_validation() {
    for piece in ["AAA=", "AAAA", "cGNt", "a\"b\\c\n"] {
        assert_eq!(
            encode_voice_audio_delta(piece),
            python::compact_ascii(&json!({
                "type": "session.output_audio.delta",
                "delta": piece,
            }))
        );
    }
    for audio in ["AAA=", "AAAAAAAA", "////AA=="] {
        assert_eq!(
            encode_phone_audio_append(audio),
            python::dumps_ascii(&json!({
                "type": "session.input_audio.append",
                "audio": audio,
            }))
        );
    }
    let mut scratch = Vec::new();
    for sample in [
        "", "====", "AA==", "AAA=", "AAAA", "AAAAAAAA", "A=AA", "bad!", "////AA==",
    ] {
        let reference = python::b64decode(sample);
        let expected_valid = reference
            .as_ref()
            .is_some_and(|b| !b.is_empty() && b.len().is_multiple_of(2));
        assert_eq!(valid_b64_pcm(sample), expected_valid, "{sample:?}");
        let ok = decode_b64_into(sample, &mut scratch);
        assert_eq!(ok, reference.is_some(), "{sample:?}");
        if let Some(expected) = reference {
            assert_eq!(scratch, expected, "{sample:?}");
        }
    }
}
