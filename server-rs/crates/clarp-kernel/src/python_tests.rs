use super::*;
use serde_json::json;

#[test]
fn a_text_is_digits_when_python_says_so() {
    for digits in [
        "0",
        "1234567890",
        "\u{663}",
        "\u{b2}",
        "\u{2460}\u{2461}",
        "4\u{2082}",
    ] {
        assert!(isdigit(digits), "{digits}");
    }
    // A fraction, a Roman numeral and a numeral of Han are numbers and no digits.
    for none in [
        "", "-1", "1.5", "1a", " 1", "\u{bd}", "\u{2167}", "\u{4e00}",
    ] {
        assert!(!isdigit(none), "{none}");
    }
}

#[test]
fn base64_is_read_as_python_reads_it_strictly() {
    assert_eq!(b64decode(""), Some(Vec::new()));
    assert_eq!(b64decode("YQ=="), Some(b"a".to_vec()));
    assert_eq!(b64decode("YWI="), Some(b"ab".to_vec()));
    assert_eq!(b64decode("YWJj"), Some(b"abc".to_vec()));
    assert_eq!(
        b64decode("YSBtYWRlLXVwIHBpY3R1cmU="),
        Some(b"a made-up picture".to_vec())
    );
    assert_eq!(b64decode("+/+/"), Some(vec![0xfb, 0xff, 0xbf]));
    for no_base64 in [
        "YQ", "YQ=", "Y===", "YQ==YQ==", "YW Jj", "YWJj\n", "YWJ-", "=YWJ", "YQ=a",
    ] {
        assert_eq!(b64decode(no_base64), None, "{no_base64:?}");
    }
    // And written as Python writes it: what is written is read back as it was.
    assert_eq!(b64encode(b""), "");
    assert_eq!(b64encode(b"a"), "YQ==");
    assert_eq!(b64encode(b"ab"), "YWI=");
    assert_eq!(b64encode(b"abc"), "YWJj");
    assert_eq!(b64encode(b"a made-up picture"), "YSBtYWRlLXVwIHBpY3R1cmU=");
    assert_eq!(b64encode(&[0xfb, 0xff, 0xbf]), "+/+/");
    let every: Vec<u8> = (0..=255).collect();
    for length in [0, 1, 2, 3, 4, 5, 255, 256] {
        let bytes = &every[..length];
        assert_eq!(
            b64decode(&b64encode(bytes)).as_deref(),
            Some(bytes),
            "{length} bytes"
        );
    }
}

#[test]
fn a_text_is_cut_into_lines_where_python_cuts_it() {
    assert_eq!(splitlines(""), Vec::<&str>::new());
    assert_eq!(splitlines("one"), ["one"]);
    assert_eq!(splitlines("one\n"), ["one"]);
    assert_eq!(splitlines("one\n\ntwo"), ["one", "", "two"]);
    assert_eq!(splitlines("a\r\nb\rc\n\rd"), ["a", "b", "c", "", "d"]);
    assert_eq!(
        splitlines("a\u{b}b\u{c}c\u{1c}d\u{1d}e\u{1e}f"),
        ["a", "b", "c", "d", "e", "f"]
    );
    assert_eq!(splitlines("a\u{85}b\u{2028}c\u{2029}"), ["a", "b", "c"]);
    // A tab and the sign before the rarer ends are no ends.
    assert_eq!(splitlines("a\tb\u{1f}c"), ["a\tb\u{1f}c"]);
    assert_eq!(first("héllo", 2), "hé");
    assert_eq!(first("hé", 5), "hé");
    assert_eq!(first("", 3), "");
}

#[test]
fn a_text_is_a_whole_number_when_python_says_so() {
    assert_eq!(int("41"), Some(41));
    assert_eq!(int(" \t+4_1\n"), Some(41));
    assert_eq!(int("-0"), Some(0));
    assert_eq!(int("-12"), Some(-12));
    assert_eq!(int("007"), Some(7));
    assert_eq!(int(&"9".repeat(60)), Some(i128::MAX));
    for no_number in [
        "", " ", "4 1", "41.0", "1e3", "4__1", "_41", "41_", "-", "+-1", "0x1f",
    ] {
        assert_eq!(int(no_number), None, "{no_number:?}");
    }
}

#[test]
fn a_fraction_is_read_as_the_number_it_is_and_written_as_python_writes_it() {
    // Read from JSON and written again: the same digits, in Python's form.
    for written in [
        "9.999999900000001e-05",
        "0.30000000000000004",
        "1.7976931348623157e+308",
        "5e-324",
        "1e+16",
        "1234567890123456.0",
        "1.2345678901234568e+16",
        "0.0001",
        "1e-05",
        "-0.0",
        "2.5",
        "100.0",
    ] {
        let read: Value = serde_json::from_str(written).unwrap();
        assert_eq!(repr(&read), written);
    }
    assert_eq!(
        repr(&json!(18_446_744_073_709_551_615_u64)),
        "18446744073709551615"
    );
    assert_eq!(repr(&json!(-7)), "-7");
}

#[test]
fn a_text_is_shown_between_the_quotes_python_chooses() {
    assert_eq!(text("plain"), "'plain'");
    assert_eq!(text("it's"), "\"it's\"");
    assert_eq!(text("say \"yes\""), "'say \"yes\"'");
    assert_eq!(text("both ' and \""), "'both \\' and \"'");
    assert_eq!(text("tab\there\n"), "'tab\\there\\n'");
    assert_eq!(text("nul\u{0}"), "'nul\\x00'");
    assert_eq!(text("no-break\u{a0}space"), "'no-break\\xa0space'");
    assert_eq!(text("zero\u{200b}width"), "'zero\\u200bwidth'");
    assert_eq!(text("blåbær 🎉"), "'blåbær 🎉'");
    assert_eq!(
        repr(&json!({ "a": [1, 2.0, null, true], "it's": "x" })),
        "{'a': [1, 2.0, None, True], \"it's\": 'x'}"
    );
    assert_eq!(
        sorted_ascii(&json!({ "b": "blåbær 🎉", "a": [1.0, 1e16], "\u{7f}": null })),
        r#"{"a":[1.0,1e+16],"b":"bl\u00e5b\u00e6r \ud83c\udf89","\u007f":null}"#
    );
}

#[test]
fn a_value_has_one_form_for_a_digest() {
    assert_eq!(
        canonical(&json!({ "b": [1, { "z": null, "a": "x" }], "a": true })),
        r#"{"a":true,"b":[1,{"a":"x","z":null}]}"#
    );
}

#[test]
fn a_value_is_written_with_pythons_spaces() {
    assert_eq!(dumps(&json!(null)), "null");
    assert_eq!(
        dumps(&json!({ "key": "build-1", "n": [1, 2.5], "ok": true, "né": "ü" })),
        r#"{"key": "build-1", "n": [1, 2.5], "ok": true, "né": "ü"}"#
    );
    assert_eq!(
        dumps(&json!([["notes.md", 3], {}])),
        r#"[["notes.md", 3], {}]"#
    );
    assert_eq!(
        dumps_ascii(&json!({ "né": "ü\u{0001}", "n": [1, 2.0] })),
        r#"{"n\u00e9": "\u00fc\u0001", "n": [1, 2.0]}"#
    );
    assert_eq!(
        compact(&json!({ "b": "x\t\"y\"\u{0000}", "a": 1.0 })),
        r#"{"b":"x\t\"y\"\u0000","a":1.0}"#
    );
}

#[test]
fn first_line_matches_splitlines_first() {
    for sample in [
        "",
        "single line",
        "\nleading newline",
        "\r\ncrlf leading",
        "first\nsecond\nthird",
        "first\r\nsecond",
        "unicode\u{2028}break",
    ] {
        assert_eq!(first_line(sample), splitlines(sample).first().copied());
    }
}
