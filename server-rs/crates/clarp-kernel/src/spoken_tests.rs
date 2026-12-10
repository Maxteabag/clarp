use super::*;

const REPLY: &str = "I looked.\n<speak>The build is green. The gate too.</speak>\nDetails \
                     below.\n<speak>Shall I land it?</speak>";

#[test]
fn what_a_reply_marks_for_the_ear_becomes_its_lines() {
    let lines = lines_of("r-abc", 7, REPLY, Some("trace-1"), 1_000);
    let said: Vec<(&str, &str, bool)> = lines
        .iter()
        .map(|line| (line.id.as_str(), line.text.as_str(), line.first))
        .collect();
    assert_eq!(
        said,
        [
            ("s-abc-1", "The build is green. The gate too.", true),
            ("s-abc-2", "Shall I land it?", true),
        ]
    );
    for line in &lines {
        assert_eq!(
            (
                line.turn,
                line.reply.as_str(),
                line.state,
                line.queued_at_ms
            ),
            (7, "r-abc", LineState::Queued, 1_000)
        );
        assert_eq!(line.trace_id.as_deref(), Some("trace-1"));
    }
    // What is not marked is read, not heard; and neither is a mark that never closes.
    assert!(lines_of("r-x", 1, "Nothing for the ear here.", None, 0).is_empty());
    assert!(lines_of("r-x", 1, "<speak>never closed", None, 0).is_empty());
    assert!(lines_of("r-x", 1, "<speak>   </speak>", None, 0).is_empty());
    // A long part is several lines, and only its first begins the part.
    let long = format!(
        "<speak>{}</speak>",
        "A sentence of some length. ".repeat(120)
    );
    let pieces = lines_of("r-long", 1, &long, None, 0);
    assert!(pieces.len() > 1, "{}", pieces.len());
    assert!(
        pieces
            .iter()
            .all(|line| line.text.chars().count() <= MOST_SIGNS)
    );
    let firsts: Vec<bool> = pieces.iter().map(|line| line.first).collect();
    assert!(firsts[0] && firsts[1..].iter().all(|first| !first));
    assert_eq!(pieces[1].id, "s-long-2");
}

#[test]
fn a_line_goes_one_way() {
    let line = lines_of("r-abc", 7, REPLY, None, 1_000).remove(0);
    // It waits; an engine takes it; it has a clip; the clip is whole.
    let kore = |bytes| Said {
        bytes,
        provider: "gemini",
        voice: "Kore",
    };
    assert_eq!(
        line.begun((1, "c.mp3"), ("gemini", "Kore"), None),
        Err(Refused::NotNow)
    );
    assert_eq!(line.ended(None, Ok(kore(9)), 2_000), Err(Refused::NotNow));
    let taken = line.claimed(1_100).unwrap();
    assert_eq!(
        (taken.state, taken.claimed_at_ms),
        (LineState::Speaking, Some(1_100))
    );
    assert_eq!(taken.claimed(1_200), Err(Refused::NotNow), "taken once");
    assert_eq!(
        taken.dropped(1_200),
        Err(Refused::NotNow),
        "what is being spoken is not taken back"
    );
    let begun = taken
        .begun((41, "1000__maximus.mp3"), ("gemini", "Kore"), Some(7))
        .unwrap();
    assert_eq!(
        (
            begun.clip_id,
            begun.clip.as_deref(),
            begun.provider.as_deref(),
            begun.voice.as_deref(),
            begun.event_id
        ),
        (
            Some(41),
            Some("1000__maximus.mp3"),
            Some("gemini"),
            Some("Kore"),
            Some(7)
        )
    );
    assert_eq!(
        begun.begun((42, "other.mp3"), ("gemini", "Kore"), None),
        Err(Refused::NotNow),
        "a line has one clip"
    );
    // Whoever ends it names the clip it made of it.
    assert_eq!(begun.ended(None, Ok(kore(1)), 1_900), Err(Refused::NotNow));
    assert_eq!(
        begun.ended(Some(40), Ok(kore(1)), 1_900),
        Err(Refused::NotNow)
    );
    let spoken = begun.ended(Some(41), Ok(kore(2_048)), 1_900).unwrap();
    assert_eq!(
        (
            spoken.state,
            spoken.bytes,
            spoken.ended_at_ms,
            spoken.error.as_deref()
        ),
        (LineState::Spoken, Some(2_048), Some(1_900), None)
    );
    assert!(spoken.state.is_over());
    assert_eq!(
        spoken.ended(Some(41), Ok(kore(1)), 2_000),
        Err(Refused::NotNow),
        "over once"
    );
    // The engine that spoke is the one that is written: the first could not begin.
    let by_another = Said {
        bytes: 5,
        provider: "cartesia",
        voice: "c-voice",
    };
    let other = begun.ended(Some(41), Ok(by_another), 1_900).unwrap();
    assert_eq!(
        (other.provider.as_deref(), other.voice.as_deref()),
        (Some("cartesia"), Some("c-voice"))
    );
    // Or the engine failed, and says why in few words.
    let failed = begun.ended(Some(41), Err(&"x".repeat(400)), 1_900).unwrap();
    assert_eq!(failed.state, LineState::Failed);
    assert_eq!(failed.error.as_deref().map(str::len), Some(300));
    // Or nothing on this Host could speak it: it is over without a clip.
    let unspoken = taken.ended(None, Err("no voice"), 1_200).unwrap();
    assert_eq!(
        (unspoken.state, unspoken.clip_id),
        (LineState::Failed, None)
    );
    // Or it is taken back before anything spoke it.
    let back = line.dropped(1_050).unwrap();
    assert_eq!(
        (back.state, back.ended_at_ms),
        (LineState::Dropped, Some(1_050))
    );
    assert_eq!(back.claimed(1_100), Err(Refused::NotNow));
    // What an app says of playing the clip is kept, with why when it could not.
    let playing = spoken.played("play-start", None);
    assert_eq!(
        (playing.played.as_deref(), playing.error.as_deref()),
        (Some("play-start"), None)
    );
    let unplayed = spoken.played("play-fail", Some("no audio session"));
    assert_eq!(unplayed.error.as_deref(), Some("no audio session"));
    assert!(PLAYED.contains(&"play-ok") && !PLAYED.contains(&"played"));
    // A clip that was played to its end is not said to be waiting again by an app
    // that is late; playing it once more is said.
    let heard = playing.played("play-ok", None);
    assert!(heard.heard_or_given_up());
    assert_eq!(
        heard.played("queued", None).played.as_deref(),
        Some("play-ok")
    );
    assert_eq!(
        heard.played("play-start", None).played.as_deref(),
        Some("play-start")
    );
}

#[test]
fn the_number_of_a_clip_is_read_as_an_app_sends_it() {
    use serde_json::json;
    let meant = |value: serde_json::Value| clip_meant(Some(&value));
    assert_eq!(clip_meant(None), Ok(Meant::ByAddress));
    assert_eq!(meant(json!(null)), Ok(Meant::ByAddress));
    assert_eq!(meant(json!("")), Ok(Meant::ByAddress));
    assert_eq!(meant(json!(0)), Ok(Meant::ByAddress));
    assert_eq!(meant(json!(false)), Ok(Meant::ByAddress));
    assert_eq!(meant(json!(true)), Ok(Meant::Clip(1)));
    assert_eq!(meant(json!(41)), Ok(Meant::Clip(41)));
    assert_eq!(meant(json!(41.9)), Ok(Meant::Clip(41)));
    assert_eq!(meant(json!("41")), Ok(Meant::Clip(41)));
    assert_eq!(meant(json!(" +4_1\n")), Ok(Meant::Clip(41)));
    assert_eq!(
        meant(json!(1_763_280_000_000_u64)),
        Ok(Meant::Clip(1_763_280_000_000))
    );
    assert_eq!(meant(json!(-3)), Ok(Meant::NoClip));
    assert_eq!(meant(json!("-3")), Ok(Meant::NoClip));
    assert_eq!(meant(json!("9".repeat(60))), Ok(Meant::NoClip));
    for no_number in [
        json!("41.5"),
        json!("x"),
        json!("  "),
        json!("4__1"),
        json!("_41"),
        json!("41_"),
        json!("-"),
        json!([41]),
        json!({"clip": 41}),
    ] {
        assert_eq!(meant(no_number.clone()), Err(NoNumber), "{no_number}");
    }
}

#[test]
fn one_line_of_an_agent_is_spoken_at_a_time_in_the_order_they_were_said() {
    let mut book = SpeechBook::new();
    assert!(book.next().is_none());
    let lines = lines_of("r-abc", 7, REPLY, None, 1_000);
    for line in &lines {
        book.apply(line);
    }
    assert_eq!(book.next().map(|line| line.id.as_str()), Some("s-abc-1"));
    assert_eq!(book.waiting().count(), 2);
    let taken = lines[0].claimed(1_100).unwrap();
    book.apply(&taken);
    assert!(book.next().is_none(), "one is being spoken");
    let begun = taken
        .begun((41, "a.mp3"), ("gemini", "Kore"), None)
        .unwrap();
    book.apply(&begun);
    assert_eq!(
        book.by_clip(41).map(|line| line.id.as_str()),
        Some("s-abc-1")
    );
    assert_eq!(
        book.by_file("a.mp3").map(|line| line.id.as_str()),
        Some("s-abc-1")
    );
    assert!(book.by_clip(42).is_none() && book.by_file("b.mp3").is_none());
    let said = Said {
        bytes: 10,
        provider: "gemini",
        voice: "Kore",
    };
    book.apply(&begun.ended(Some(41), Ok(said), 1_500).unwrap());
    assert_eq!(book.next().map(|line| line.id.as_str()), Some("s-abc-2"));
    assert_eq!(book.lines().len(), 2);
    assert_eq!(
        book.get("s-abc-1").map(|line| line.state),
        Some(LineState::Spoken)
    );
    assert_eq!(book.of_reply("r-abc").count(), 2);
    assert_eq!(book.of_reply("r-other").count(), 0);
    // What was over long ago is forgotten; what still waits is not, however old.
    book.forget_before(1_500);
    assert_eq!(book.lines().len(), 2, "over at that moment: kept");
    book.forget_before(1_501);
    let left: Vec<&str> = book.lines().iter().map(|line| line.id.as_str()).collect();
    assert_eq!(left, ["s-abc-2"]);
}

#[test]
fn a_line_begun_long_before_a_restart_is_not_begun_again() {
    let mut book = SpeechBook::new();
    let lines = lines_of("r-abc", 7, REPLY, None, 1_000);
    let recent = lines[0]
        .claimed(100_000)
        .unwrap()
        .begun((1, "a.mp3"), ("gemini", "Kore"), Some(3))
        .unwrap();
    let old = lines[1].claimed(10_000).unwrap();
    book.apply(&recent);
    book.apply(&old);
    // The Host comes back a little over two minutes after the older one was begun.
    let now = 10_000 + BEGUN_AGAIN_WITHIN_MS + 1;
    let after = book.after_a_restart(now);
    assert_eq!(after.len(), 2);
    let again = &after[0];
    assert_eq!(
        (
            again.state,
            again.claimed_at_ms,
            again.clip_id,
            again.clip.as_deref(),
            again.event_id
        ),
        (LineState::Queued, None, None, None, None),
        "begun a moment ago: it waits again, without the clip that was cut off"
    );
    let over = &after[1];
    assert_eq!(
        (over.state, over.error.as_deref(), over.ended_at_ms),
        (LineState::Failed, Some(CUT_OFF), Some(now))
    );
    // What waits and what is over is left as it is.
    let mut settled = SpeechBook::new();
    settled.apply(&lines[0]);
    settled.apply(&lines[1].dropped(5).unwrap());
    assert!(settled.after_a_restart(now).is_empty());
    // Unless it has waited for a Host that was away too long: it is not spoken then.
    let late = settled.after_a_restart(1_000 + WAITS_AT_MOST_MS + 1);
    assert_eq!(late.len(), 1);
    assert_eq!(
        (late[0].state, late[0].error.as_deref()),
        (LineState::Dropped, Some(WAITED_TOO_LONG))
    );
    assert!(settled.after_a_restart(1_000 + WAITS_AT_MOST_MS).is_empty());
}

#[test]
fn the_clips_an_app_missed_are_offered_again() {
    let said = Said {
        bytes: 10,
        provider: "gemini",
        voice: "Kore",
    };
    // Six clips of one reply, announced a second apart from 100 s on.
    let text = "<speak>one</speak>".repeat(6);
    let clips: Vec<Line> = lines_of("r-a", 1, &text, None, 0)
        .into_iter()
        .zip(1_u64..)
        .map(|(line, number)| {
            let at = 100_000 + i64::try_from(number).unwrap() * 1_000;
            let begun = line.claimed(at).unwrap();
            let begun = begun
                .begun((number, "a.mp3"), ("gemini", "Kore"), Some(number + 50))
                .unwrap();
            begun.ended(Some(number), Ok(said), at + 500).unwrap()
        })
        .collect();
    let now = 110_000;
    let offered = |lines: &[Line], now: i64| -> Vec<u64> {
        let lines: Vec<&Line> = lines.iter().collect();
        let places = offered_again(&lines, now);
        places
            .into_iter()
            .map(|place| lines[place].clip_id.unwrap())
            .collect()
    };
    // The newest three, in the order they were announced.
    assert_eq!(offered(&clips, now), [4, 5, 6]);
    // One that was played, and one that could not be, are not offered; older ones are.
    let mut some = clips.clone();
    some[5] = some[5].played("play-ok", None);
    some[4] = some[4].played("play-fail", Some("no session"));
    assert_eq!(offered(&some, now), [2, 3, 4]);
    // One an app holds back is offered however old it is, beside the newest three.
    some[0] = some[0].played("held", None);
    assert_eq!(offered(&some, now), [1, 2, 3, 4]);
    let later = now + OFFERED_AGAIN_WITHIN_MS;
    assert_eq!(offered(&some, later), [1]);
    // One that is still being spoken is offered: its beginning can be heard already.
    let mut speaking = clips.clone();
    speaking.truncate(1);
    let more = lines_of("r-b", 2, "<speak>two</speak>", None, 0).remove(0);
    let more = more.claimed(109_000).unwrap();
    speaking.push(
        more.begun((9, "b.mp3"), ("gemini", "Kore"), Some(90))
            .unwrap(),
    );
    assert_eq!(offered(&speaking, now), [1, 9]);
    // One no engine finished is not, and neither is a line that has no clip.
    let failed = speaking[1].ended(Some(9), Err("cut"), 109_500).unwrap();
    let waiting = lines_of("r-c", 3, "<speak>three</speak>", None, 0).remove(0);
    assert_eq!(offered(&[failed, waiting], now), Vec::<u64>::new());
}
