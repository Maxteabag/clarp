use super::*;

#[test]
fn requires_explicit_managed_mode_scoped_credentials_and_a_safe_destination() {
    let org = Some("https://org.example.invalid");
    let token = || Some("test".to_owned());
    for mode in [None, Some("personal"), Some("runner")] {
        assert!(Reporter::new(mode, org, token()).is_none());
    }
    assert!(Reporter::new(Some("managed"), None, token()).is_none());
    assert!(Reporter::new(Some("managed"), org, None).is_none());
    for bad in [
        "http://example.invalid",
        "http://127.0.0.1:80@example.invalid",
        "https://me@example.invalid",
        "https://example.invalid/?query",
        "https://example.invalid/#anchor",
        "file:///",
    ] {
        assert!(Reporter::new(Some("managed"), Some(bad), token()).is_none());
    }
    assert!(Reporter::new(Some("managed"), org, token()).is_some());
}

#[test]
fn retry_is_bounded_and_a_new_transition_preempts_the_backoff() {
    let mut s = Schedule::default();
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    assert!(s.due(false, start));
    s.sent(false, start, false);
    assert!(!s.due(false, at(86_400)));
    assert!(s.due(true, start));
    s.sent(true, start, false);
    assert!(!s.due(true, at(119)));
    assert!(s.due(true, at(120)));
    s.sent(true, at(120), true);
    assert!(!s.due(true, at(121)));
    assert!(s.due(false, at(121)));
    for (attempt, retry) in [(121, 123), (123, 131), (131, 161)] {
        s.sent(false, at(attempt), true);
        assert!(!s.due(false, at(retry - 1)));
        assert!(s.due(false, at(retry)));
    }
    s.sent(false, at(161), true);
    assert!(!s.due(false, at(86_400)));
    assert!(s.due(true, at(162)));
}

#[test]
fn scoped_org_credentials_are_removed_from_child_processes() {
    let names = ["POD_ORG_TOKEN", "CLARP_ORG_TOKEN", "POD_ORG_HOST_TOKEN"];
    let command = clarp_child::prepared("unused", Some(&names));
    for name in names {
        assert!(
            command
                .get_envs()
                .all(|(key, value)| key != name || value.is_none())
        );
        assert!(clarp_child::environment(None).any(|(key, value)| key == name && value.is_none()));
    }
}
