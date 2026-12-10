use super::*;

#[test]
fn a_janitor_that_cannot_run_is_told_which_jobs_do_not_run_here() {
    for job in RUN_HERE {
        assert!(runs_here(job, false) && runs_here(job, true), "{job}");
    }
    assert!(!runs_here(SEATS_JOB, false) && runs_here(SEATS_JOB, true));
    for job in ["heartbeat-decider", "task-labels", ""] {
        assert!(!runs_here(job, false) && !runs_here(job, true), "{job}");
    }
    assert_eq!(
        cannot_run(false),
        "This Host does not run a janitor whose job is Heartbeat keeper, Hotseat switcher or \
         Task labels: this janitor is made, set and paused here, and nothing \
         starts it. Nothing was turned on. The Hotseat switcher runs on a \
         Host that keeps the logins itself (--accounts select) and was told the owner's tool \
         for the account seats."
    );
    assert_eq!(
        cannot_run(true),
        "This Host does not run a janitor whose job is Heartbeat keeper or \
         Task labels: this janitor is made, set and paused here, and nothing starts it. \
         Nothing was turned on."
    );
}

/// Antigravity over ACP shares the plain card's conversation store, so its janitors are
/// shut off from it the same way: an isolated run is taken for either card, and a
/// janitor seeded isolated keeps it.
#[test]
fn a_janitor_on_either_antigravity_card_can_run_isolated() {
    for backend in ["agy", "agy-acp"] {
        let run = execution(
            "scheduled-prompt",
            Some(&json!({"isolated": true})),
            backend,
        )
        .unwrap_or_else(|refused| panic!("{backend}: {refused:?}"));
        assert_eq!(
            Value::Object(run),
            json!({"executor": "ephemeral", "provider": backend, "isolated": true}),
            "{backend}"
        );
        assert_eq!(
            Value::Object(execution("scheduled-prompt", None, backend).unwrap()),
            json!({"executor": "ephemeral", "provider": backend}),
            "{backend}"
        );
        assert!(isolates(backend), "{backend}");
    }
    let saved = json!({"executor":"ephemeral","provider":"agy","isolated":true});
    let run = execution("scheduled-prompt", Some(&saved), "agy-acp").unwrap();
    assert_eq!(Value::Object(run), saved);
    // The other cards are refused as before, and in the same words.
    let refused = execution(
        "scheduled-prompt",
        Some(&json!({"isolated": true})),
        "claude",
    );
    assert!(format!("{refused:?}").contains("Isolated execution is an Antigravity option"));
    assert!(!isolates("claude"));
}
