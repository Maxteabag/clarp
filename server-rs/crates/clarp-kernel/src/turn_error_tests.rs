use super::*;

fn oslo() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("Europe/Oslo").unwrap_or(jiff::tz::TimeZone::UTC)
}

fn ms(text: &str) -> i64 {
    text.parse::<jiff::Timestamp>()
        .map(|at| at.as_millisecond())
        .unwrap_or_default()
}

fn ids(error: &Value) -> Vec<&str> {
    error["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|action| action["id"].as_str())
        .collect()
}

#[test]
fn the_codex_call_id_rejection_is_an_invalid_request_with_a_fresh_session_first() {
    let said = "Invalid response.create payload: Invalid 'input[29].call_id': string too long. \
                    Expected a string with maximum length 64, but got a string with length 71 instead.";
    let error = explained_in(
        &Failure {
            said,
            backend: "codex",
            model: "gpt-6.1",
            message_id: "u1",
            ..Failure::default()
        },
        &oslo(),
    );
    assert_eq!(error["code"], "invalid_request");
    assert_eq!(ids(&error), ["fresh_retry", "switch_model", "copy_details"]);
    assert!(
        error["text"]["nb"]
            .as_str()
            .unwrap_or("")
            .starts_with("Codex avviste")
    );
    assert_eq!(error["detail"], said);
}

#[test]
fn the_empty_tool_result_400_is_an_invalid_request() {
    let said = "Turn failed.\n\nAPI Error: 400 messages.125.content.1.tool_result: content cannot \
                    be empty if `is_error` is true";
    assert_eq!(code_of("", said), "invalid_request");
    let other = said.replace("125", "23");
    assert_eq!(
        fingerprint("invalid_request", "claude", raw_words(said)),
        fingerprint("invalid_request", "claude", raw_words(&other)),
        "the same failure at another index collapses",
    );
}

#[test]
fn a_usage_limit_says_its_reset_in_both_languages_and_offers_to_try_then() {
    let at = ms("2026-11-28T10:00:00Z");
    let resets = ms("2026-11-28T17:27:00Z");
    let error = explained_in(
        &Failure {
            kind: failures::USAGE_LIMIT,
            said: "You've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)",
            backend: "claude",
            message_id: "u4",
            resets_at_ms: Some(resets),
            at_ms: at,
            ..Failure::default()
        },
        &oslo(),
    );
    assert_eq!(error["code"], "usage_limit");
    assert_eq!(
        error["text"]["nb"],
        "Claude-kontoen din er tom for kvote til kl. 18:27. Prøv igjen da, eller bytt modell."
    );
    assert_eq!(error["actions"][0]["id"], "retry_at");
    assert_eq!(error["actions"][0]["at_ms"], resets);
    assert_eq!(error["actions"][0]["label"]["en"], "Try again at 18:27");
    assert_eq!(error["actions"][0]["label"]["nb"], "Prøv igjen kl. 18:27");
}

#[test]
fn an_old_row_reads_its_reset_off_its_words() {
    let at = ms("2026-11-27T05:00:00Z");
    let error = explained_in(
        &Failure {
            kind: "usage_limit",
            said: "Usage limit reached · resets 10:10.\n\nYou've hit your 5-hour limit · resets 10:10am (Europe/Oslo)",
            backend: "claude",
            message_id: "u",
            at_ms: at,
            row: true,
            ..Failure::default()
        },
        &oslo(),
    );
    assert_eq!(error["resets_at_ms"], ms("2026-11-27T09:10:00Z"));
    assert_eq!(
        error["detail"],
        "You've hit your 5-hour limit · resets 10:10am (Europe/Oslo)"
    );
}

#[test]
fn a_tools_own_words_give_the_reset() {
    let at = ms("2026-11-28T10:00:00Z");
    let zone = oslo();
    assert_eq!(
        said_reset(
            "You've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)",
            at,
            &zone
        ),
        Some(ms("2026-11-28T17:27:00Z"))
    );
    assert_eq!(
        said_reset(
            "You've hit your weekly limit · resets Dec 2, 7pm (Europe/Oslo)",
            at,
            &zone
        ),
        Some(ms("2026-12-02T18:00:00Z"))
    );
    assert_eq!(
        said_reset("Usage limit reached · resets Wed 19:00.", at, &zone),
        Some(ms("2026-12-02T18:00:00Z"))
    );
    assert_eq!(said_reset("You've hit your usage limit.", at, &zone), None);
    assert_eq!(
        said_reset("Usage limit reached · resets 30 Nov 18:27.", at, &zone),
        Some(ms("2026-11-30T17:27:00Z"))
    );
    assert_eq!(
        said_reset("Usage limit reached · resets 2 Jan 2027 18:27.", at, &zone),
        Some(ms("2027-01-02T17:27:00Z"))
    );
    assert_eq!(
        said_reset("resets 12am (UTC/Unknown)", at, &zone),
        Some(ms("2026-11-28T23:00:00Z")),
        "an unknown zone is the system's: midnight in Oslo"
    );
    assert_eq!(
        said_reset("resets 10:10am (America/New_York)", at, &zone),
        Some(ms("2026-11-28T15:10:00Z")),
        "a named zone says the time in it"
    );
}

#[test]
fn credits_are_billing_and_offer_no_retry() {
    let error = explained(&Failure {
        kind: "usage_limit",
        said: "Usage limit reached.\n\nYour workspace is out of credits. Ask your workspace owner to refill in order to continue.",
        backend: "codex",
        message_id: "u",
        row: true,
        ..Failure::default()
    });
    assert_eq!(error["code"], "billing");
    assert_eq!(ids(&error), ["switch_model", "copy_details"]);
}

#[test]
fn an_expired_sign_in_offers_to_sign_in_to_its_backend() {
    let error = explained(&Failure {
        said: "Failed to authenticate: OAuth session expired and could not be refreshed",
        backend: "claude",
        message_id: "u",
        ..Failure::default()
    });
    assert_eq!(error["code"], "auth");
    assert_eq!(error["actions"][0]["id"], "sign_in");
    assert_eq!(error["actions"][0]["backend"], "claude");
}

#[test]
fn the_rest_of_the_real_failures_read_as_their_codes() {
    let cases = [
        (
            "Connection lost — retries exhausted.\n\nAPI Error: Can't reach the API server — check your internet or DNS (EAI_AGAIN)\nclaude exited with code 1",
            "connection",
        ),
        (
            "agy exited rc=1: status=ERROR: Your previous response was blocked by content safety filters",
            "refused",
        ),
        (
            "thread/resume failed: thread 01a1 already has an active writer (code -32600)",
            "session_locked",
        ),
        (
            "Prompt is too long · the request is ~1050000 tokens (limit 1000000)",
            "prompt_too_long",
        ),
        (
            "exceeded retry limit, last status: 429 Too Many Requests",
            "provider_busy",
        ),
        ("claude exited with code 143", "runner_exit"),
        (
            "Waiting for a claude account with available usage",
            "usage_limit",
        ),
        ("claude reported an error", "unknown"),
        (
            "API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy",
            "refused",
        ),
        (
            r#"{"error":{"type":"invalid_request_error","message":"context_length_exceeded"}}"#,
            "prompt_too_long",
        ),
        (
            "stream disconnected: {\"type\":\"function_call\",\"call_id\":\"call_1\"} connection reset",
            "connection",
        ),
    ];
    for (said, code) in cases {
        assert_eq!(code_of("", said), code, "{said}");
    }
}

#[test]
fn no_message_means_no_retry() {
    let error = explained(&Failure {
        said: "claude exited with code 1",
        backend: "claude",
        ..Failure::default()
    });
    assert_eq!(ids(&error), ["copy_details"]);
}

#[test]
fn every_code_has_both_languages() {
    for code in CODES {
        let kind = match code {
            "usage_limit" | "billing" => "usage_limit",
            other => other,
        };
        let error = explained(&Failure {
            kind,
            said: "x",
            backend: "codex",
            message_id: "u",
            ..Failure::default()
        });
        assert!(
            !error["text"]["en"].as_str().unwrap_or("").is_empty(),
            "{code}"
        );
        assert!(
            !error["text"]["nb"].as_str().unwrap_or("").is_empty(),
            "{code}"
        );
    }
}
