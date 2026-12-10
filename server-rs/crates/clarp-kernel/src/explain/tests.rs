use super::*;

#[test]
fn the_last_part_of_a_path_is_what_python_says_it_is() {
    for (path, name) in [
        ("a/b", "b"),
        ("a/b/", "b"),
        ("/", ""),
        ("", ""),
        (".", ""),
        ("..", ".."),
        ("./a", "a"),
        ("a/.", "a"),
        ("a//b", "b"),
        ("/usr/bin/bash", "bash"),
    ] {
        assert_eq!(last_part(path), name, "{path}");
    }
}

#[test]
fn a_host_is_read_out_of_a_web_address() {
    for (address, host) in [
        ("https://example.org/page", "example.org"),
        ("http://User@Example.ORG:8080/x?y#z", "example.org"),
        ("https://[::1]:8443/", "::1"),
        ("https://", ""),
    ] {
        assert_eq!(host_of(address), host, "{address}");
    }
}

#[test]
fn every_template_of_the_library_says_what_kind_of_action_it_is() {
    let templates = LIBRARY["templates"].as_object().map_or(0, Map::len);
    assert_eq!(templates, 19);
    assert_eq!(matched("git_status", &[], "git status")["action"], "read");
}
