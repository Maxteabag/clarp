use super::*;

#[test]
fn a_moment_is_written_and_read_back() {
    for (ms, written) in [
        (0, "1970-01-01T00:00:00Z"),
        (1_900_000_000_000, "2030-03-17T17:46:40Z"),
        (951_782_400_000, "2000-02-29T00:00:00Z"),
        (253_402_300_799_000, "9999-12-31T23:59:59Z"),
    ] {
        assert_eq!(moment(ms), written);
        assert_eq!(from_text(written), Some(ms), "{written}");
    }
    // Parts of a second are dropped when a moment is written.
    assert_eq!(moment(1_900_000_000_999), "2030-03-17T17:46:40Z");
    // Read as Python's `fromisoformat` reads it: with how far from UTC, with parts of a
    // second, with a space, and without a word of where (UTC).
    let at = Some(1_900_000_000_000);
    assert_eq!(from_text("2030-03-17T18:46:40+01:00"), at);
    assert_eq!(from_text("2030-03-17T12:46:40-05:00"), at);
    assert_eq!(from_text("2030-03-17 17:46:40"), at);
    assert_eq!(
        from_text("2030-03-17T17:46:40.250Z"),
        Some(1_900_000_000_250)
    );
    for odd in [
        "",
        "soon",
        "1900000000",
        "2030-03-17",
        "2030-13-17T00:00:00Z",
        "nan",
    ] {
        assert_eq!(from_text(odd), None, "{odd:?}");
    }
}

#[test]
fn an_id_follows_from_what_it_names() {
    let named = json!({ "b": 1, "a": "x" });
    let id = canonical_id("puw-", &named, 32);
    assert_eq!(id.len(), 36);
    assert_eq!(id, canonical_id("puw-", &json!({ "a": "x", "b": 1 }), 32));
    assert_ne!(id, canonical_id("puw-", &json!({ "a": "y", "b": 1 }), 32));
}
