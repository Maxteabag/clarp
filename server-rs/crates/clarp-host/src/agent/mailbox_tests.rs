//! The mailbox and the reads of an agent still being opened.

use super::*;

/// Issue 935: a read asked of an agent that is still being opened, before its glance is
/// read, waits for the glance and is answered from it while the agent's opening is still
/// held: nothing of it goes to the agent's own thread, which is busy opening. A read once
/// there is no glance to have goes to that thread, as before.
#[tokio::test]
async fn a_read_asked_before_the_glance_is_answered_from_it_while_the_opening_is_held() {
    use clarp_ports::log::LogEngine as _;
    let (mut handle, rx) = agent_mailbox();
    let opening = View {
        broken: Some(OPENING.to_string()),
        ..(**handle.view.borrow()).clone()
    };
    let (view_tx, view) = watch::channel(Arc::new(opening.clone()));
    handle.view = view;
    let asked = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.tail(10, Which::All).await })
    };
    tokio::task::yield_now().await;
    assert!(!asked.is_finished(), "a read waits for the glance");
    assert!(
        rx.try_recv().is_err(),
        "and not in the opening agent's mailbox"
    );

    // What its log committed: one row.
    let root = std::env::temp_dir().join(format!("clarp-glance-read-{}", std::process::id()));
    let profile = clarp_actor::Profile {
        agent_id: "a1".to_string(),
        session: "maximus".to_string(),
        conversation_id: "conv-1".to_string(),
        dir: root.join("agents/a1"),
        run_dir: root.join("run"),
        cwd: root.join("work"),
        model: None,
        effort: None,
        told: None,
        tool_env: Vec::new(),
        stop_grace_ms: 3_000,
        keep_spools: false,
        accounts: clarp_kernel::recovery::Accounts::None,
        epoch: "epoch-test".to_string(),
        hides_coordination: false,
    };
    let engine = clarp_store_mem::MemEngine::new();
    let codecs = clarp_codec::standard_set("zstd").unwrap();
    let backend: Arc<dyn clarp_backend::Backend> =
        Arc::new(clarp_backend::scripted::Scripted::echo());
    let log = engine.open(&profile.dir, codecs.clone()).unwrap();
    let (mut writer, _) = Actor::open(profile.clone(), backend.clone(), log, 1_000).unwrap();
    assert!(
        writer
            .note("n-committed", "committed before the restart", 1_001)
            .unwrap()
            .0
    );
    let committed = writer.tail(10).unwrap();
    let read = engine.read_committed(&profile.dir, codecs).unwrap();
    let glance = Actor::glance(
        profile,
        backend,
        read,
        1_002,
        &mut clarp_actor::Phases::default(),
    )
    .unwrap();
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(clarp_ports::clock::SystemClock);

    // The glance is read, and its view says so; the opening is still held.
    handle.glance.set(Some(Arc::new(Glance {
        actor: Mutex::new(glance),
        clock,
    })));
    view_tx.send_replace(Arc::new(View {
        glanced: true,
        ..opening
    }));
    let page = asked.await.unwrap().unwrap();
    assert_eq!(page.entries.len(), committed.entries.len());
    assert_eq!(page.latest_revision, committed.latest_revision);
    assert_eq!(
        page.entries.last().map(|row| row.entry.id().to_string()),
        Some("n-committed".to_string())
    );
    assert!(
        rx.try_recv().is_err(),
        "the opening agent's mailbox was never asked"
    );

    // A worker that goes without deciding its glance (its thread could not be started)
    // leaves no read waiting: the read goes to the mailbox, which says the agent is closed.
    let (mut gone, closed) = agent_mailbox();
    gone.view = watch::channel(Arc::new(View {
        glanced: false,
        ..(**handle.view.borrow()).clone()
    }))
    .1;
    let producer = GlanceProducer(gone.glance.clone());
    let read = {
        let gone = gone.clone();
        tokio::spawn(async move { gone.tail(10, Which::All).await })
    };
    tokio::task::yield_now().await;
    assert!(!read.is_finished(), "a read waits for the glance");
    drop(closed);
    drop(producer);
    let refused = tokio::time::timeout(Duration::from_secs(5), read).await;
    assert!(
        matches!(refused, Ok(Ok(Err(_)))),
        "the read is answered that the agent is closed"
    );

    // Where there is no glance to have, the agent's own thread answers, once it is open.
    handle.glance.set(None);
    let asked = {
        let handle = handle.clone();
        tokio::spawn(async move { handle.tail(10, Which::All).await })
    };
    let waiting = tokio::task::spawn_blocking(move || rx.recv().ok().map(|ask| ask.kind()));
    assert_eq!(waiting.await.unwrap(), Some("Tail"));
    asked.abort();
    let _ = std::fs::remove_dir_all(root);
}

fn agent_mailbox() -> (AgentHandle, mpsc::Receiver<Ask>) {
    let (tx, rx) = mpsc::channel();
    let (_, view) = watch::channel(Arc::new(View {
        team_activity_ms: 0,
        last_real_message_ms: 0,
        native_goal: None,
        latest_turn_start: 0,
        latest_turn_activity: None,
        stalled_since: None,
        status: never_ran(),
        newest: None,
        visible_previews: Default::default(),
        working: None,
        can_leave_note: false,
        ended: None,
        finished: None,
        backend: "scripted",
        jobs: Vec::new(),
        provider_mirrors: BTreeMap::new(),
        provider_bindings: Vec::new(),
        books: Arc::default(),
        speech: Arc::default(),
        broken: None,
        owner_waits: Default::default(),
        glanced: false,
    }));
    (
        AgentHandle {
            slot: Arc::new(Mutex::new(ChannelState::Running(tx))),
            view,
            close: Arc::default(),
            alive: Arc::default(),
            glance: Arc::default(),
            route: Arc::default(),
            log_maintenance: Arc::default(),
            committed_log: Arc::default(),
        },
        rx,
    )
}

#[test]
fn compact_if_dormant_skips_running_agent_without_invoking_closure() {
    let (agent, _rx) = agent_mailbox();
    assert!(!agent.is_dormant());
    let ran = agent.compact_if_dormant(|_, _| true);
    assert!(ran.is_none());
}

#[test]
fn a_later_close_waits_for_the_first_reply_without_sending_another_request() {
    let (agent, rx) = agent_mailbox();
    assert!(!agent.close(Duration::ZERO));
    let Ask::Close(reply) = rx.try_recv().unwrap() else {
        panic!("expected a close request");
    };
    let again = agent.clone();
    assert!(!again.close(Duration::ZERO));
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    drop(reply);
    assert!(again.close(Duration::ZERO));
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn admission_is_fenced_during_a_tombstone_write_and_restored_if_it_fails() {
    let (agent, rx) = agent_mailbox();
    let original = agent.clone();
    let answer = agent.keep_removal(|| {
        assert!(matches!(original.enqueue(Ask::LoginChanged), Err(Unavailable(why, _)) if why == REMOVING));
        Err(Unavailable::new("storage failed".into()))
    });
    assert!(matches!(answer, Err(Unavailable(why, _)) if why == "storage failed"));
    original.enqueue(Ask::LoginChanged).unwrap();
    assert!(matches!(rx.try_recv(), Ok(Ask::LoginChanged)));
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn a_ready_deadline_gets_a_turn_under_continuous_mail() {
    let (tx, rx) = mpsc::channel();
    let now = Instant::now();
    let mut mailbox = Mailbox::default();
    tx.send(0).unwrap();
    for batch in 0..2 {
        for n in 0..32 {
            let expected = batch * 32 + n;
            tx.send(expected + 1).unwrap();
            assert_eq!(mailbox.next(&rx, Some(now), now), Ok(expected));
        }
        // Mail is still waiting. The timeout branch runs due work before
        // the 33rd message, then gives the mailbox its turn again.
        assert_eq!(
            mailbox.next(&rx, Some(now), now),
            Err(RecvTimeoutError::Timeout)
        );
    }
    for _ in 0..33 {
        tx.send(64).unwrap();
        assert_eq!(mailbox.next(&rx, None, now), Ok(64));
    }
    assert_eq!(
        mailbox.next(&rx, Some(now + Duration::from_secs(1)), now),
        Ok(64)
    );
    drop(tx);
    assert_eq!(
        mailbox.next(&rx, None, now),
        Err(RecvTimeoutError::Disconnected)
    );
}

#[test]
fn drain_matching_coalesces_duplicates_without_reordering_other_mail() {
    let (tx, rx) = mpsc::channel();
    let now = Instant::now();
    let mut mailbox = Mailbox::default();
    for item in ["spool", "spool", "get-log", "spool", "send", "spool"] {
        tx.send(item).unwrap();
    }
    assert_eq!(mailbox.next(&rx, None, now), Ok("spool"));
    mailbox.drain_matching(&rx, |item| *item == "spool");
    assert!(!mailbox.is_empty());
    assert_eq!(mailbox.next(&rx, None, now), Ok("get-log"));
    assert_eq!(mailbox.next(&rx, None, now), Ok("send"));
    assert!(mailbox.is_empty());
}

#[test]
fn should_keep_dormant_books_requires_recent_heavy_unpaused_active_agent() {
    let now_ms = 1_800_000_000_000_i64;
    let recent = Some(now_ms - HEAVY_RECENT_MS);
    let stale = Some(now_ms - HEAVY_RECENT_MS - 1);

    assert!(should_keep_dormant_books(
        false,
        false,
        false,
        HEAVY_AGENT_SEQ,
        recent,
        now_ms
    ));
    assert!(
        !should_keep_dormant_books(false, false, false, HEAVY_AGENT_SEQ, stale, now_ms),
        "stale heavy agents (>12h) must drop BooksSnapshot on idle retirement"
    );
    assert!(!should_keep_dormant_books(
        false,
        false,
        false,
        HEAVY_AGENT_SEQ,
        None,
        now_ms
    ));
    assert!(!should_keep_dormant_books(
        false,
        false,
        false,
        HEAVY_AGENT_SEQ - 1,
        recent,
        now_ms
    ));
    assert!(!should_keep_dormant_books(
        false,
        false,
        true,
        HEAVY_AGENT_SEQ,
        recent,
        now_ms
    ));
    assert!(!should_keep_dormant_books(
        false,
        true,
        false,
        HEAVY_AGENT_SEQ,
        recent,
        now_ms
    ));
    assert!(!should_keep_dormant_books(
        true,
        false,
        false,
        HEAVY_AGENT_SEQ,
        recent,
        now_ms
    ));
}

#[test]
fn ask_resets_idle_retire_skips_background_and_read_only_probes() {
    let (queue_tx, _) = oneshot::channel();
    let (exp_tx, _) = oneshot::channel();
    let (tail_tx, _) = oneshot::channel();
    let (row_tx, _) = oneshot::channel();
    let (label_tx, _) = oneshot::channel();
    let (resume_tx, _) = oneshot::channel();
    let (deleg_tx, _) = mpsc::channel();

    assert!(!Ask::VisitProvider("native-1".into()).resets_idle_retire());
    assert!(!Ask::ExpireProviderLinks("native-1".into()).resets_idle_retire());
    assert!(!Ask::RefreshTelling.resets_idle_retire());
    assert!(!Ask::LoginChanged.resets_idle_retire());
    assert!(!Ask::AccountBack.resets_idle_retire());
    assert!(!Ask::Queue { answer: queue_tx }.resets_idle_retire());
    assert!(
        !Ask::Experience {
            since: 0,
            now: 1,
            answer: exp_tx,
        }
        .resets_idle_retire()
    );
    assert!(
        !Ask::Tail {
            limit: 10,
            which: Which::All,
            answer: tail_tx,
        }
        .resets_idle_retire()
    );
    assert!(
        !Ask::Row {
            id: "row-1".into(),
            answer: row_tx,
        }
        .resets_idle_retire()
    );
    assert!(
        !Ask::Delegation {
            command: DelegationCommand::Inspect(None),
            answer: deleg_tx,
        }
        .resets_idle_retire()
    );

    assert!(Ask::SpoolChanged.resets_idle_retire());
    assert!(
        Ask::Label {
            text: "working".into(),
            answer: label_tx,
        }
        .resets_idle_retire()
    );
    assert!(
        Ask::Resume {
            by: "user".into(),
            answer: resume_tx,
        }
        .resets_idle_retire()
    );
}

#[test]
fn non_waking_helpers_read_cached_view_and_books() {
    let (agent, _rx) = agent_mailbox();
    assert!(agent.books_if_loaded().is_some());
    let (backend, dormant) = agent.peek_dormant_or_running(|view, dormant| (view.backend, dormant));
    assert_eq!(backend, "scripted");
    assert!(!dormant);
}
