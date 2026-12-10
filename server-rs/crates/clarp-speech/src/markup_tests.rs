use super::*;

#[test]
fn a_growing_message_hides_what_its_row_hides_and_waits_for_a_whole_tag() {
    assert_eq!(growing_display("Plain text."), "Plain text.");
    assert_eq!(growing_display("Now <"), "Now ");
    assert_eq!(growing_display("Now <spe"), "Now ");
    assert_eq!(growing_display("Now </spea"), "Now ");
    assert_eq!(growing_display("Now <speak lang=\"e"), "Now ");
    assert_eq!(growing_display("Now <speak>"), "Now <speak>");
    assert_eq!(growing_display("Done <oai-mem-citation>notes"), "Done ");
    assert_eq!(
        growing_display("Done <oai-mem-citation>n</oai-mem-citation>."),
        "Done ."
    );
    // A `<` that is text, not a tag, stays, and so does what follows it.
    assert_eq!(growing_display("x < 5"), "x < 5");
    assert_eq!(growing_display("a <3"), "a <3");
    assert_eq!(
        growing_display("for (i = 0; i<n; i++) done"),
        "for (i = 0; i<n; i++) done"
    );
    assert_eq!(growing_display("if a<b and more"), "if a<b and more");
    assert_eq!(growing_display("a<b"), "a", "it could still become <break");
    assert_eq!(growing_display("HashMap<K"), "HashMap<K");
    assert_eq!(growing_display("<speak\nlater"), "<speak\nlater");
    assert_eq!(growing_display("Now <break/"), "Now ");
    assert_eq!(growing_display("Now <vox"), "Now ");
    // A tail too long to be a tag being written is shown.
    let long = format!("<speak {}", "a".repeat(100));
    assert_eq!(growing_display(&long), long);
}

#[test]
fn the_written_part_of_a_reply_is_what_is_outside_its_spoken_blocks() {
    assert_eq!(
        written_part("<speak>The gist.</speak>\n\nThe answer."),
        "\n\nThe answer."
    );
    assert_eq!(
        written_part("Before <speak voice=\"a\">said</speak> after"),
        "Before  after"
    );
    assert_eq!(written_part("<speak>Only spoken.</speak>"), "");
    assert_eq!(written_part("Written. <speak>still arriving"), "Written. ");
    assert_eq!(written_part("No markup."), "No markup.");
}

#[test]
fn what_is_shown_has_no_voice_markup() {
    assert_eq!(
        clean_for_display("<speak>hello there</speak>", false),
        "hello there"
    );
    assert_eq!(
        clean_for_display("So <vox>um,</vox> it's done", false),
        "So it's done"
    );
    assert_eq!(
        clean_for_display(
            "<speak>Oh <vox>[laughing]</vox> that worked. [sigh] Finally.</speak>\nSee [the docs](https://x.y) and [x] done [1].",
            false
        ),
        "Oh that worked. Finally.\nSee [the docs](https://x.y) and [x] done [1]."
    );
    assert_eq!(clean_for_display("", true), "");
    assert_eq!(
        clean_for_display("a\n\n b  <break time=\"1s\"/> c", true),
        "a b c"
    );
}

#[test]
fn what_is_metadata_is_neither_shown_nor_spoken() {
    let raw = "Visible reply.\n<oai-mem-citation><citation_entries>x</citation_entries></oai-mem-citation>";
    assert_eq!(strip_hidden_blocks(raw), "Visible reply.\n");
    assert_eq!(clean_for_display(raw, false), "Visible reply.");
    assert_eq!(spoken_for_tts(raw), "Visible reply.");
    // One that is still arriving has no end yet, and a block ends with its own tag only.
    assert_eq!(
        strip_hidden_blocks("Visible.\n<oai-mem-citation><citation_entries>partial"),
        "Visible.\n"
    );
    assert_eq!(
        spoken_for_tts(
            "Visible. <environment_context>private </oai-mem-citation>still private</environment_context>"
        ),
        "Visible."
    );
    assert!(
        !spoken_for_tts("All done. <team>refactored the parser</team> Cheers.")
            .contains("parser")
    );
}

#[test]
fn what_is_spoken_keeps_the_fillers_words_and_the_pauses() {
    let out = spoken_for_tts(
        r#"<vox>um</vox> ready <break time="300ms"/><speed ratio="0.9">now</speed>"#,
    );
    assert_eq!(out, r#"um ready <break time="300ms"/>now"#);
    assert_eq!(
        strip_ssml_for_plain_tts(r#"one<break time="300ms"/>two"#),
        "one two"
    );
    assert_eq!(
        strip_ssml_for_plain_tts(
            r#"ready <break time="350ms"/> now, <speed ratio="0.9">go</speed><volume value="+2dB">loud</volume><emotion name="calm"/>"#
        ),
        "ready now, go loud"
    );
    let spoken = spoken_for_tts("Oh, <vox>[laughing]</vox> that worked.");
    assert_eq!(spoken, "Oh, [laughing] that worked.");
    assert_eq!(strip_emotion_tags(&spoken), "Oh, that worked.");
    assert_eq!(
        strip_emotion_tags(r#"Done [sigh]. <break time="300ms"/> Next"#),
        r#"Done. <break time="300ms"/> Next"#
    );
    assert_eq!(strip_emotion_tags("keep [x] and [1]"), "keep [x] and [1]");
}

#[test]
fn a_long_spoken_text_is_cut_into_pieces_and_nothing_is_lost() {
    let text = (0..120)
        .map(|n| {
            format!("Sentence {n} contains enough words to exercise provider-safe splitting.")
        })
        .collect::<Vec<_>>()
        .join(" ");
    let chunks = spoken_chunks_for_tts(&text, 500);
    assert!(chunks.len() > 1);
    assert!(chunks.iter().all(|chunk| {
        let n = chunk.chars().count();
        n > 0 && n <= 500
    }));
    assert_eq!(chunks.join(" "), spoken_for_tts(&text));
    // Never inside a pause tag.
    let text = format!(
        "{} <break time=\"350ms\"/> {} tail words here.",
        "A".repeat(75),
        "B".repeat(75)
    );
    let chunks = spoken_chunks_for_tts(&text, 100);
    assert!(
        chunks.iter().all(
            |chunk| !chunk.contains("<break") || chunk.contains(r#"<break time="350ms"/>"#)
        )
    );
    assert_eq!(chunks.join(" "), spoken_for_tts(&text));
    assert!(spoken_chunks_for_tts("", 500).is_empty());
}

#[test]
fn only_what_is_inside_speak_is_spoken_block_by_block() {
    let reply = "Working on it.\n<speak>First block. <vox>um</vox> still first.</speak>\nA table nobody reads aloud.\n<speak>Second block!</speak>";
    assert_eq!(
        spoken_pieces(reply),
        vec![
            ("First block. um still first.".to_string(), true),
            ("Second block!".to_string(), true)
        ]
    );
    assert!(spoken_pieces("Nothing here is for the ear.").is_empty());
    assert!(
        spoken_pieces("<speak>not closed yet").is_empty(),
        "a block is spoken when it is whole"
    );
    assert_eq!(
        speak_blocks(r#"<speak lang="en">x</speak>"#, false),
        Vec::<String>::new()
    );
    assert_eq!(
        speak_blocks(r#"<speak lang="en">x</speak>"#, true),
        vec!["x"]
    );
}
