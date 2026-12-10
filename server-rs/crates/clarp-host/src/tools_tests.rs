use super::*;

#[test]
fn a_status_label_is_a_few_words_that_fit_a_header() {
    assert_eq!(shorten_label("Building"), ("Building".to_string(), false));
    assert_eq!(
        shorten_label("  Awaiting   Domi "),
        ("Awaiting Domi".to_string(), false)
    );
    assert_eq!(shorten_label(""), (String::new(), false));
    assert_eq!(
        shorten_label("Running the whole test suite again"),
        ("Running the whole".to_string(), true),
        "three words at most"
    );
    assert_eq!(
        shorten_label("Reconciling conformance differences"),
        ("Reconciling".to_string(), true),
        "and twenty characters"
    );
    assert_eq!(
        shorten_label("Supercalifragilisticexpialidocious"),
        ("Supercalifragilistic".to_string(), true)
    );
}

#[test]
fn a_conversation_fork_may_not_start_jobs_or_agents() {
    let call = |tool: &str, argv: &[&str], fork: bool| ToolCall {
        tool: tool.to_string(),
        argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
        env: fork
            .then(|| (clarp_actor::fork::FORK_ENV.to_string(), "1".to_string()))
            .into_iter()
            .collect(),
        ..ToolCall::default()
    };
    let refused = |tool: &str, argv: &[&str]| fenced(&call(tool, argv, true));
    for (tool, argv) in [
        (
            "pod-agent-bg",
            &["hazel", "job-upsert", "j1", "build", "Build"][..],
        ),
        (
            "clarp-agent-bg",
            &["hazel", "job-upsert", "j1", "build", "Build"][..],
        ),
        (
            "pod-agent-bg",
            &["hazel", "job-restart", "j1", "build", "Build"][..],
        ),
        (
            "clarp-agent-bg",
            &["hazel", "job-restart", "j1", "build", "Build"][..],
        ),
        ("pod-admin", &["agent", "create", "--name", "x"][..]),
        ("clarp-admin", &["agent", "create", "--name", "x"][..]),
        ("pod-admin", &["agent", "fork", "--task", "x"][..]),
        ("clarp-admin", &["agent", "fork", "--task", "x"][..]),
    ] {
        let exit = refused(tool, argv).map(|answer| answer.exit);
        assert_eq!(
            exit,
            Some(NOT_IN_A_FORK),
            "{tool} {argv:?} is refused in a fork"
        );
        assert!(
            fenced(&call(tool, argv, false)).is_none(),
            "outside a fork: as ever"
        );
    }
    for (tool, argv) in [
        ("pod-admin", &["prompt", "--to", "x", "--text", "y"][..]),
        ("clarp-admin", &["prompt", "--to", "x", "--text", "y"][..]),
        ("pod-admin", &["tell-user", "--text", "y"][..]),
        ("clarp-admin", &["tell-user", "--text", "y"][..]),
        ("pod-agent-bg", &["hazel", "list"][..]),
        ("clarp-agent-bg", &["hazel", "list"][..]),
    ] {
        assert!(
            refused(tool, argv).is_none(),
            "{tool} {argv:?} is the fork's to use"
        );
    }
}

#[tokio::test]
async fn call_ledger_replays_completed_and_coalesces_inflight_writes() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ledger = Arc::new(CallLedger::default());
    let runs = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();

    let first = {
        let ledger = ledger.clone();
        let runs = runs.clone();
        tokio::spawn(async move {
            ledger
                .run_idempotent("admin:clarp-admin", Some("call-abc123"), || async move {
                    let n = runs.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    ToolAnswer::printed(0, format!("ok-{n}"))
                })
                .await
        })
    };
    started_rx.await.unwrap();

    // A concurrent retry with the same call_id awaits the first run without executing again.
    let second = {
        let ledger = ledger.clone();
        let runs = runs.clone();
        tokio::spawn(async move {
            ledger
                .run_idempotent("admin:clarp-admin", Some("call-abc123"), || async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    ToolAnswer::printed(0, "should-not-run")
                })
                .await
        })
    };
    tokio::task::yield_now().await;
    let _ = release_tx.send(());
    let a1 = first.await.unwrap();
    let a2 = second.await.unwrap();
    assert_eq!(a1, ToolAnswer::printed(0, "ok-1"));
    assert_eq!(a2, a1);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // A late retry after completion replays the exact answer without re-running.
    let a3 = ledger
        .run_idempotent("admin:clarp-admin", Some("call-abc123"), || async {
            runs.fetch_add(1, Ordering::SeqCst);
            ToolAnswer::printed(0, "should-not-run-either")
        })
        .await;
    assert_eq!(a3, a1);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // Another scope or malformed id is isolated / not cached.
    let other_scope = ledger
        .run_idempotent("device-2:clarp-admin", Some("call-abc123"), || async {
            let n = runs.fetch_add(1, Ordering::SeqCst) + 1;
            ToolAnswer::printed(0, format!("ok-{n}"))
        })
        .await;
    assert_eq!(other_scope, ToolAnswer::printed(0, "ok-2"));
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    // Polling replies (`again_ms`) are never cached.
    let poll1 = ledger
        .run_idempotent("admin:clarp-admin", Some("call-poll"), || async {
            runs.fetch_add(1, Ordering::SeqCst);
            ToolAnswer::again(250)
        })
        .await;
    assert_eq!(poll1.again_ms, Some(250));
    let poll2 = ledger
        .run_idempotent("admin:clarp-admin", Some("call-poll"), || async {
            runs.fetch_add(1, Ordering::SeqCst);
            ToolAnswer::printed(0, "settled")
        })
        .await;
    assert_eq!(poll2, ToolAnswer::printed(0, "settled"));
    assert_eq!(runs.load(Ordering::SeqCst), 4);
}
