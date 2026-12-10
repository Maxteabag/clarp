use super::*;

#[test]
fn messages_that_waited_together_are_numbered_in_order_and_one_is_its_own_words() {
    assert_eq!(together(&["only"]), "only");
    let prompt = together(&["first", "second\nline", "third"]);
    assert!(prompt.starts_with(TOGETHER));
    let body = &prompt[TOGETHER.len()..];
    assert_eq!(body, "\n\n[1]\nfirst\n\n[2]\nsecond\nline\n\n[3]\nthird");
}

#[test]
fn a_users_words_are_read_back_without_the_record_before_them() {
    // What has no record is as it was, to the last space.
    assert_eq!(without_restored("  Plain words.  "), "  Plain words.  ");
    assert_eq!(without_restored(""), "");
    // What `restored` put before a message is taken away again.
    let told = restored(
        "Antigravity",
        &[(true, "The word is heron.")],
        "What was it?",
    );
    assert_ne!(told, "What was it?");
    assert_eq!(without_restored(&told), "What was it?");
    // Twice, and with words of the user's before it.
    let twice = format!("Before. {told} and {told}");
    assert_eq!(
        without_restored(&twice),
        "Before. \n\nWhat was it? and \n\nWhat was it?"
    );
    // A record that was cut off takes what follows its beginning with it.
    let cut = format!("Kept.  {RESTORED_OPEN}\nUser: and then nothing");
    assert_eq!(without_restored(&cut), "Kept.");
}

#[test]
fn a_conversation_its_tool_let_go_of_is_told_again_before_the_message() {
    // Nothing was said, or nothing that is anything: the message is itself.
    assert_eq!(restored("Antigravity", &[], "Go on"), "Go on");
    assert_eq!(
        restored("Antigravity", &[(true, "   "), (false, "\n")], "Go on"),
        "Go on"
    );
    // What was said, the oldest first, each by who said it, between the marks; then the
    // message. What is for the ear only is told as it is shown.
    let said = [
        (true, "The word is heron."),
        (false, "<speak>Kept.</speak>"),
        (true, "  "),
        (true, "And the bird is grey."),
    ];
    let told = restored("Antigravity", &said, "What was the word?");
    let kept = clarp_speech::markup::clean_for_display("<speak>Kept.</speak>", false);
    assert!(!kept.contains('<'), "{kept}");
    assert_eq!(
        told,
        format!(
            "--- Clarp restored conversation ---\n[Antigravity no longer has this \
                 conversation (it prunes old ones), so it continues in a new one. Below is \
                 Clarp's record of it, most recent last; carry on from it. The new message \
                 follows the record.]\n\nUser: The word is heron.\n\nAssistant: {kept}\n\n\
                 User: And the bird is grey.\n--- End Clarp restored conversation ---\n\n\
                 What was the word?"
        )
    );
    // Of one long thing both ends are kept, and what was between them is marked.
    let long = format!(
        "{}{}{}",
        "a".repeat(3_000),
        "m".repeat(3_000),
        "z".repeat(3_000)
    );
    let told = restored("Antigravity", &[(false, &long)], "Go on");
    let ends = format!(
        "Assistant: {}\n[\u{2026}]\n{}\n{RESTORED_CLOSE}",
        "a".repeat(2_000),
        "z".repeat(2_000)
    );
    assert!(told.contains(&ends));
    assert!(!told.contains("mm"));
    // More than a command line carries: the most recent is kept, in whole things only.
    // Twenty of 3,993 signs each, 60,000 bytes in all: the newest fourteen (worked out
    // with the Python Host's own loop).
    let many: Vec<(bool, String)> = (0..20)
        .map(|n| (n % 2 == 0, format!("{n:02} {}", "x".repeat(3_990))))
        .collect();
    let many: Vec<(bool, &str)> = many
        .iter()
        .map(|(by_user, text)| (*by_user, text.as_str()))
        .collect();
    let told = restored("Antigravity", &many, "Go on");
    assert_eq!(
        told.matches("\n\nUser: ").count() + told.matches("\n\nAssistant: ").count(),
        14
    );
    assert!(told.contains("]\n\nUser: 06 x"), "the oldest that is kept");
    assert!(!told.contains("Assistant: 05 "));
    assert!(told.contains("Assistant: 19 x"));
    assert!(told.ends_with(&format!("x\n{RESTORED_CLOSE}\n\nGo on")));
    // It is bytes that are counted, not signs: of the same twenty in signs of two bytes
    // each, the newest seven.
    let many: Vec<(bool, String)> = (0..20)
        .map(|n| (n % 2 == 0, format!("{n:02} {}", "\u{e9}".repeat(3_990))))
        .collect();
    let many: Vec<(bool, &str)> = many
        .iter()
        .map(|(by_user, text)| (*by_user, text.as_str()))
        .collect();
    let told = restored("Antigravity", &many, "Go on");
    assert_eq!(
        told.matches("\n\nUser: ").count() + told.matches("\n\nAssistant: ").count(),
        7
    );
    assert!(
        told.contains("]\n\nAssistant: 13 \u{e9}"),
        "the oldest that is kept"
    );
    assert!(!told.contains("User: 12 "));
}

#[test]
fn the_texts_are_there() {
    for key in [
        "guidance",
        "head",
        "split",
        "speak_by_hook",
        "speak_at_head",
        "neutral",
        "light",
        "conversational",
        "human",
        "gemini_tags",
        "tail",
    ] {
        assert!(!text(key).is_empty(), "{key}");
    }
    assert_eq!(narration(0), "");
    assert!(narration(1).starts_with("Narration level: milestones."));
    assert_eq!(narration(-7), narration(0));
    assert_eq!(narration(40), narration(3));
    assert_eq!(narration_options()[3]["label"], "Running commentary");
}

#[test]
fn nobody_is_told_nothing_and_a_name_is_told_with_how_it_speaks() {
    assert_eq!(who("  ", "Personality: any.", true), None);
    assert_eq!(
        who(" Zed ", "", true).as_deref(),
        Some("You are Zed."),
        "a name no persona has"
    );
    assert_eq!(
        who("Zed", " Personality: dry. ", true).as_deref(),
        Some("You are Zed. Personality: dry.")
    );
    assert_eq!(
        who("Zed", "Personality: dry.", false).as_deref(),
        Some("You are Zed.")
    );
    assert!(
        who("Mike", "", true)
            .unwrap()
            .starts_with("You are Mike. Personality: ")
    );
    assert_eq!(whose("Zed", " "), "");
    assert!(whose("", "zed-1").starts_with("This turn belongs to Clarp session zed-1. "));
}

#[test]
fn a_prompt_is_headed_and_read_without_its_head() {
    let prompt = headed("the guidance", Some("You are Zed."), "Hello.");
    assert_eq!(
        prompt,
        "[voice-mode] the guidance\n\nYou are Zed.\n\n--- user message ---\nHello."
    );
    assert_eq!(unheaded(&prompt), "Hello.");
    assert_eq!(unheaded(&format!("\"{prompt}\"")), "Hello.");
    assert_eq!(unheaded("Hello."), "Hello.");
    assert_eq!(
        unheaded("[voice-mode] and no end"),
        "[voice-mode] and no end"
    );
    assert_eq!(unheaded("\""), "\"");
    assert_eq!(unheaded(""), "");
}

#[test]
fn a_level_of_an_agents_own_is_found_by_any_of_its_names() {
    let setting = Humanness::stored(
        Some("7"),
        Some(r#"{"mike": 2, " Zed-01 ": 0, "x": 11, "y": true}"#),
    );
    assert_eq!(setting.usual, 7);
    assert_eq!(setting.of(&["Mike", "mike-1a2b"]), 2);
    assert_eq!(setting.of(&["Zed", "ZED-01"]), 0);
    assert_eq!(
        setting.of(&["x", "y", ""]),
        7,
        "what is no level is not kept"
    );
    assert_eq!(
        Humanness::stored(Some("many"), Some("[]")),
        Humanness::default()
    );
    assert_eq!(Humanness::stored(Some("99"), None).usual, 10);
    let (usual, of_agents) = setting.kept();
    assert_eq!(
        (usual.as_str(), of_agents.as_str()),
        ("7", r#"{"mike":2,"zed-01":0}"#)
    );
    assert_eq!(Humanness::stored(Some(&usual), Some(&of_agents)), setting);
}

#[test]
fn a_moved_answer_keeps_its_tool_blocks_whole_where_a_restored_one_is_cut() {
    let answer = format!(
        "Looked.\n\n[Tool call: Read]\nResult:\n> {}",
        "a".repeat(9_000)
    );
    let said = [(true, "Read it."), (false, answer.as_str())];
    let moved = carried("Codex", "Claude Code", &said, "Next?");
    assert!(moved.contains(&answer), "carried whole");
    assert!(moved.contains("moved from Claude Code to Codex"));
    assert!(moved.ends_with("\n\nNext?"));
    let kept = restored("Codex", &said, "Next?");
    assert!(
        !kept.contains(&answer),
        "a restored one keeps both ends of 4,000 signs"
    );
}

#[test]
fn a_carried_opening_keeps_its_head_whole_and_the_newest_within_its_room() {
    let older = "o".repeat(30_000);
    let newer = "n".repeat(30_000);
    let said = [(true, older.as_str()), (false, newer.as_str())];
    let head = format!("[Clarp: summary]\n{}", "s".repeat(20_000));
    let opening =
        carried_opening("Antigravity", "Claude Code", Some(&head), &said, 40_000).unwrap();
    assert!(opening.starts_with(RESTORED_OPEN));
    assert!(opening.ends_with(RESTORED_CLOSE));
    assert!(opening.contains(&head), "the head is never cut");
    let head_at = opening.find("[Clarp: summary]").unwrap();
    // The newest fits beside the head; the older does not. Each is cut to both its ends.
    assert!(opening.contains("Assistant: nnn"));
    assert!(!opening.contains("User: ooo"));
    assert!(head_at < opening.find("Assistant: ").unwrap());
    assert_eq!(
        opened(Some(&opening), "Next?"),
        format!("{opening}\n\nNext?")
    );
    assert_eq!(opened(None, "Next?"), "Next?");
    assert_eq!(carried_opening("A", "B", None, &[], 60_000), None);
}

#[test]
fn turn_never_injects_intention_note() {
    let plain = Turn {
        persona: "Mike".to_string(),
        spoken: None,
        call: None,
        text_ack: false,
        intention: None,
        ..Turn::default()
    };
    assert_eq!(plain.beside("mike"), beside("Mike", "mike", None));
    assert_eq!(plain.at_head("mike"), at_head("Mike", "mike", None));
    assert!(!plain.beside("mike").contains("[Intention captured:"));
    assert!(!plain.at_head("mike").contains("[Intention captured:"));

    // Even when the compatibility field is populated, zero intention prompt tax is emitted.
    let with_intention = Turn {
        intention: Some("int-abc123".to_string()),
        ..plain.clone()
    };
    assert_eq!(with_intention.beside("mike"), plain.beside("mike"));
    assert_eq!(with_intention.at_head("mike"), plain.at_head("mike"));
    for rendered in [
        with_intention.beside("mike"),
        with_intention.at_head("mike"),
    ] {
        assert!(!rendered.contains("[Intention captured:"), "{rendered}");
        assert!(!rendered.contains("clarp-admin intention"), "{rendered}");
    }

    let in_voice_call = Turn {
        call: Some("[Group call] You are Mike.".to_string()),
        ..with_intention
    };
    let rendered = in_voice_call.beside("mike");
    assert!(!rendered.contains("[Intention captured:"));
    assert!(rendered.ends_with("\n\n[Group call] You are Mike."));
}

#[test]
fn primed_turn_omits_static_boilerplate_and_suppresses_empty_head() {
    let turn1 = Turn {
        persona: "Mike".to_string(),
        ..Turn::default()
    };
    let t1_beside = turn1.beside("mike-1234");
    let t1_head = turn1.at_head("mike-1234");
    assert!(t1_beside.starts_with("You are running inside Clarp."));
    assert!(t1_beside.contains("This turn belongs to Mike (Clarp session mike-1234)."));
    assert_eq!(t1_beside, t1_head);

    // Primed plain text turn: zero repeated guidance or whose, zero wrapper.
    let turn2 = Turn {
        persona: "Mike".to_string(),
        include_guidance: false,
        include_whose: false,
        ..Turn::default()
    };
    assert_eq!(turn2.beside("mike-1234"), "");
    assert_eq!(turn2.at_head("mike-1234"), "");
    assert_eq!(
        headed(&turn2.at_head("mike-1234"), None, "Hello."),
        "Hello."
    );

    // 30-turn plain text conversation saves >95% of boilerplate bytes.
    let old_30 = t1_beside.len() * 30;
    let new_30 = t1_beside.len() + turn2.beside("mike-1234").len() * 29;
    assert!(
        new_30 * 4 <= old_30,
        "expected >=75% reduction: old={old_30}, new={new_30}"
    );

    // Persona rename on a primed session emits only `whose` without repeating `guidance`.
    let renamed = Turn {
        persona: "Michael".to_string(),
        include_guidance: false,
        include_whose: true,
        ..Turn::default()
    };
    let renamed_beside = renamed.beside("mike-1234");
    assert!(!renamed_beside.contains("You are running inside Clarp."));
    assert!(
        renamed_beside.starts_with("This turn belongs to Michael (Clarp session mike-1234).")
    );

    // Primed voice turn emits voice directives cleanly without repeated guidance/whose.
    let voice = Turn {
        persona: "Mike".to_string(),
        spoken: Some(Sound::default()),
        include_guidance: false,
        include_whose: false,
        ..Turn::default()
    };
    let voice_beside = voice.beside("mike-1234");
    assert!(!voice_beside.contains("You are running inside Clarp."));
    assert!(!voice_beside.contains("This turn belongs to"));
    assert!(voice_beside.starts_with("This turn arrived via the user's phone over voice."));
    assert!(voice_beside.contains("<speak>"));
    let voice_head = voice.at_head("mike-1234");
    assert!(!voice_head.contains("You are running inside Clarp."));
    assert!(!voice_head.contains("This turn belongs to"));
    assert!(voice_head.starts_with("This reply is read aloud over text-to-speech:"));

    // Primed turn pays zero intention prompt tax even if `intention` is set.
    let with_intention = Turn {
        persona: "Mike".to_string(),
        intention: Some("int-xyz".to_string()),
        include_guidance: false,
        include_whose: false,
        ..Turn::default()
    };
    assert_eq!(with_intention.beside("mike-1234"), "");
    assert_eq!(with_intention.at_head("mike-1234"), "");

    let with_call = Turn {
        persona: "Mike".to_string(),
        call: Some("[Group call] You are Mike.".to_string()),
        include_guidance: false,
        include_whose: false,
        ..Turn::default()
    };
    assert_eq!(with_call.beside("mike-1234"), "[Group call] You are Mike.");

    let with_ack = Turn {
        persona: "Mike".to_string(),
        text_ack: true,
        include_guidance: false,
        include_whose: false,
        ..Turn::default()
    };
    let ack_text = with_ack.beside("mike-1234");
    assert!(!ack_text.starts_with('\n'));
    assert!(ack_text.contains(
        "Otherwise, before any other tool, use `clarp-admin tell-user --from mike-1234"
    ));
}
