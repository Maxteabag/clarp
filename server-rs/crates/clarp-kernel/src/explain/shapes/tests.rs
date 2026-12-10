use super::*;

#[test]
fn a_word_is_given_to_a_shell_as_python_quotes_it() {
    for (word, quoted) in [
        ("", "''"),
        ("src", "src"),
        ("/srv/app-1/a_b.c", "/srv/app-1/a_b.c"),
        ("my dir", "'my dir'"),
        ("it's", "'it'\"'\"'s'"),
        ("a$b", "'a$b'"),
        ("\u{e9}t\u{e9}", "'\u{e9}t\u{e9}'"),
    ] {
        assert_eq!(shell_quote(word), quoted, "{word}");
    }
}

#[test]
fn a_part_is_read_back_as_it_was_written() {
    let parts = split(&bash("cd /srv && timeout 5 cat a.txt > out.txt"), "a key");
    assert_eq!(parts.len(), 1);
    let part = &parts[0];
    assert_eq!((part.cwd.as_str(), part.program.as_str()), ("/srv", "cat"));
    assert_eq!(part.legacy.len(), 2);
    assert_eq!(&Part::from_json(&part.to_json()), part);
}

#[test]
fn a_command_of_no_word_is_told_as_one_piece() {
    for command in [
        "# only a comment",
        "bash -c ''",
        ";",
        "&&",
        "|",
        "   # indented",
        "bash -lc '# z'",
        "sh -c ';'",
    ] {
        let parts = split(&bash(command), "a key");
        assert_eq!(parts.len(), 1, "{command}");
        assert!(parts[0].exact, "{command}");
        assert_eq!(parts[0].reason, "opaque", "{command}");
    }
}
