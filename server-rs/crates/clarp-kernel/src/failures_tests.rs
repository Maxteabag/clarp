use super::*;

#[test]
fn a_turn_that_waited_for_the_network_in_vain_says_the_network_was_gone() {
    let said = "API Error: Can't reach the API server (EAI_AGAIN)";
    assert_eq!(classify_error(said), CONNECTION);
    let gone = network_gone(said);
    assert_eq!(
        gone,
        "No network for 15 minutes: API Error: Can't reach the API server (EAI_AGAIN)"
    );
    // Still read as the connection it was, and said once however often it is given.
    assert_eq!(classify_error(&gone), CONNECTION);
    assert_eq!(network_gone(&gone), gone);
    assert_eq!(network_gone(""), "No network for 15 minutes");
    let told = told(CONNECTION, &gone, "", Known::default());
    assert_eq!(
        told.message,
        "This computer had no network for 15 minutes, so the turn stopped. Send it again \
             once it is online"
    );
    assert!(told.row.contains("EAI_AGAIN"), "{}", told.row);
    assert!(told.summary.ends_with("Your message is saved."));
    // A connection lost while the network was there says what it always said.
    assert_eq!(
        super::told(CONNECTION, said, "", Known::default()).message,
        "Connection lost — retries exhausted"
    );
}

#[test]
fn a_prompt_too_long_for_the_model_is_read_before_what_its_count_looks_like() {
    // Claude Code 2.1.321's words, and the same with a count that reads as a server error,
    // after the tool's bad exit.
    for said in [
        "Prompt is too long · the request is ~1050000 tokens (limit 1000000)",
        "Prompt is too long · the request is ~1,529,000 tokens (limit 1,000,000)\nclaude exited with code 1",
    ] {
        assert_eq!(classify_error(said), PROMPT_TOO_LONG, "{said}");
        assert_eq!(prompt_too_long(said), said);
    }
    assert_eq!(prompt_too_long(""), "Prompt is too long");
    assert_eq!(
        prompt_too_long(" Request too large "),
        "Prompt is too long: Request too large"
    );
    // A provider's own words for a context that is too long are read the same way: the
    // user is offered to compact (Claude) or a fresh session, not a try that fails again.
    assert_eq!(
        classify_error(
            r#"{"error":{"type":"invalid_request_error","message":"context_length_exceeded"}}"#
        ),
        PROMPT_TOO_LONG
    );
    let told = told(PROMPT_TOO_LONG, "Prompt is too long", "m", Known::default());
    assert_eq!(
        told.summary,
        "This conversation is too long for the model. Compact it or start a new one. Your \
             message is saved."
    );
}

#[test]
fn a_missing_folder_is_read_by_its_mark_and_told_in_a_sentence_that_names_it() {
    let said = clarp_spool::folder_missing("/work/helper", false);
    assert_eq!(classify_error(&said), FOLDER_MISSING);
    assert_eq!(missing_folder(&said), Some("/work/helper"));
    assert!(never_started(FOLDER_MISSING) && never_started(NOT_STARTED));
    // A tool's own words of a missing file are no such thing.
    assert_ne!(
        classify_error("flock: No such file or directory (os error 2)"),
        FOLDER_MISSING
    );
    assert_eq!(missing_folder("flock: No such file or directory"), None);
    let told = told(FOLDER_MISSING, &said, "m", Known::default());
    let sentence = "This agent's folder /work/helper no longer exists. Recreate it, or make \
             a new agent in another folder";
    assert_eq!(told.message, sentence);
    assert_eq!(told.row, format!("{sentence}."));
    assert_eq!(told.summary, format!("{sentence}. Your message is saved."));
    assert_eq!(told.provider_message, "");
    // A file where the folder should be is said to be no folder.
    let file = clarp_spool::folder_missing("/work/helper", true);
    assert_eq!(classify_error(&file), FOLDER_MISSING);
    assert_eq!(
        told_of(&file),
        "This agent's folder /work/helper is not a folder. Recreate it as a folder, or make \
             a new agent in another folder"
    );
}

fn told_of(said: &str) -> String {
    told(FOLDER_MISSING, said, "m", Known::default()).message
}

#[test]
fn the_order_of_the_wordings_is_the_reading() {
    // A watchdog kills with a signal: a timeout, not a stop.
    assert_eq!(
        classify_error("watchdog killed the turn (SIGTERM)"),
        TIMEOUT
    );
    // A stopped turn prints a broken pipe as it goes: a stop, never tried again.
    assert_eq!(
        classify_error("SIGTERM: socket connection was closed"),
        INTERRUPTED
    );
    // A limit that advertises a plan is a limit.
    assert_eq!(
        classify_error("usage limit reached; upgrade your plan"),
        USAGE_LIMIT
    );
    assert_eq!(classify_error("  "), UNKNOWN);
    assert_eq!(classify_error("nothing anyone has a word for"), UNKNOWN);
}

#[test]
fn a_usage_limit_named_only_to_be_denied_is_none() {
    // Claude Code 2.1.321, when its provider's servers hold requests back for a moment.
    let held = "API Error: Server is temporarily limiting requests (not your usage limit) · \
                    Number of request tokens has exceeded your per-minute rate limit";
    assert_eq!(classify_error(held), TRANSIENT);
    assert_eq!(
        classify_error("Server is temporarily limiting requests (not your usage limit)"),
        TRANSIENT
    );
    assert!(!usage_limit_resets(held));
    assert!(provider_busy(held));
    assert!(provider_busy(
        "API Error: 529 Overloaded. This is a server-side issue, usually temporary"
    ));
    // A number of the 500s in other words is transient, and says nothing of the provider.
    assert_eq!(classify_error("failed at cli.js:512"), TRANSIENT);
    assert!(!provider_busy("failed at cli.js:512"));
    // A limit that is one is read as one, as before.
    assert_eq!(
        classify_error("You've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)"),
        USAGE_LIMIT
    );
    assert_eq!(classify_error("Claude usage limit reached"), USAGE_LIMIT);
}

#[test]
fn the_time_a_limit_resets_is_told_in_the_hosts_zone_with_its_day_when_not_today() {
    let oslo = jiff::tz::TimeZone::get("Europe/Oslo").unwrap();
    // 23 Nov 2026, 14:00 in Oslo (UTC+1), and 6:27 pm the same day.
    let said = 1_795_438_800_000;
    let at = 1_795_454_832_000;
    let time_of = |at_ms, zone: &jiff::tz::TimeZone| {
        reset_time_in(
            Resets {
                at_ms,
                said_at_ms: said,
            },
            zone,
        )
    };
    assert_eq!(time_of(at, &oslo).as_deref(), Some("18:27"));
    assert_eq!(
        time_of(at, &jiff::tz::TimeZone::UTC).as_deref(),
        Some("17:27")
    );
    let day = 86_400_000;
    assert_eq!(time_of(at + day, &oslo).as_deref(), Some("Tue 18:27"));
    assert_eq!(time_of(at + 6 * day, &oslo).as_deref(), Some("Sun 18:27"));
    assert_eq!(
        time_of(at + 7 * day, &oslo).as_deref(),
        Some("30 Nov 18:27")
    );
    assert_eq!(
        time_of(at + 40 * day, &oslo).as_deref(),
        Some("2 Jan 2027 18:27")
    );
    assert_eq!(time_of(i64::MAX, &oslo), None);
    // The row and the agent's state say it after the sentence, and the tool's words stay
    // below it. Without a reset, as before.
    let words = "You've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)";
    let resets = Resets {
        at_ms: at,
        said_at_ms: said,
    };
    let known = Known {
        resets: Some(resets),
        ..Known::default()
    };
    let row = told_limit(words, known);
    let time = reset_time_in(resets, &jiff::tz::TimeZone::system()).unwrap();
    assert_eq!(row.message, format!("Usage limit reached · resets {time}"));
    assert_eq!(
        row.row,
        format!("Usage limit reached · resets {time}.\n\n{words}")
    );
    assert_eq!(
        row.summary,
        format!("Usage limit reached · resets {time}. Your message is saved.")
    );
    assert_eq!(
        told_limit(words, Known::default()).message,
        "Usage limit reached"
    );
    // Only a usage limit is told a reset.
    let other = told(TRANSIENT, "overloaded", "", known);
    assert_eq!(other.message, sentence(TRANSIENT, ""));
    assert_eq!(with_reset("Waiting", None), "Waiting");
}

fn told_limit(words: &str, known: Known) -> Told {
    told(USAGE_LIMIT, words, "", known)
}

#[test]
fn a_window_that_resets_is_waited_for_and_a_bill_is_not() {
    assert!(usage_limit_resets("Claude usage limit reached"));
    assert!(usage_limit_resets(
        "Subscription quota exhausted. Your usage window resets at 14:00"
    ));
    assert!(!usage_limit_resets(
        "Subscription quota exhausted. Your credits reset at 14:00"
    ));
    assert!(!usage_limit_resets("You exceeded your current quota"));
    assert!(!usage_limit_resets("ECONNRESET"));
}

#[test]
fn a_turn_that_waits_for_an_account_says_so_in_two_forms() {
    let usage = account_wait_message("claude", Some(""));
    assert_eq!(usage, "Waiting for a claude account with available usage");
    let model = account_wait_message("claude", Some("claude-opus-5-5"));
    assert!(is_account_wait_message(&usage) && is_account_wait_message(&model));
    assert!(is_account_wait_message(&account_wait_message("agy", None)));
    assert!(!is_account_wait_message(&format!("{usage}.")));
}
