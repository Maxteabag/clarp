use super::*;

fn msg(id: &str, role: &str, text: &str, ts: i64) -> SessionMessage {
    SessionMessage {
        id: id.to_string(),
        role: role.to_string(),
        text: text.to_string(),
        timestamp_ms: ts,
        origin: role.to_string(),
    }
}

#[test]
fn valid_history_id_rejects_traversal_and_malformed_ids() {
    assert!(valid_history_id("hist-0123456789abcdef"));
    assert!(valid_history_id("hist-abc_123-XYZ"));
    assert!(!valid_history_id(""));
    assert!(!valid_history_id("hist-"));
    assert!(!valid_history_id("other-123"));
    assert!(!valid_history_id("hist-../etc/passwd"));
    assert!(!valid_history_id("hist-a/b"));
    assert!(!valid_history_id("hist-a.json"));
}

#[test]
fn truncate_chars_is_utf8_safe_and_bounded() {
    assert_eq!(truncate_chars("hello", 10), "hello");
    assert_eq!(truncate_chars("hello world", 5), "hell\u{2026}");
    let norwegian = "ÆØÅ blåbærsyltetøy og kaffe";
    let cut = truncate_chars(norwegian, 10);
    assert!(cut.chars().count() <= 10);
    assert!(cut.ends_with('\u{2026}'));
}

#[test]
fn derive_title_and_preview_prefer_user_messages() {
    let msgs = vec![
        msg("m1", "system", "System init", 100),
        msg(
            "m2",
            "user",
            "Build contact session history\nwith second line",
            200,
        ),
        msg("m3", "assistant", "Working on it", 300),
        msg("m4", "user", "Add restore endpoint too", 400),
    ];
    assert_eq!(derive_title(&msgs), "Build contact session history");
    assert_eq!(derive_preview(&msgs), "Add restore endpoint too");
}

#[test]
fn deterministic_digest_captures_initial_topic_and_recent_turns() {
    let msgs = vec![
        msg("m1", "user", "Refactor the billing service", 100),
        msg("m2", "assistant", "Updated invoice calculation", 200),
        msg("m3", "user", "Check tax rounding edge cases", 300),
        msg("m4", "assistant", "Verified half-even rounding", 400),
    ];
    let digest = deterministic_digest(&msgs);
    assert!(digest.contains("Refactor the billing service"));
    assert!(digest.contains("Verified half-even rounding"));
    assert!(digest.chars().count() <= SUMMARY_DIGEST_MAX_CHARS);
}
