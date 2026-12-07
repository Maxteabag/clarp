//! Archived agents stay dormant at startup (no OS worker thread or open log.db), retire their
//! worker thread promptly when archived, and lazily wake on conversation read or restore.

use super::*;

fn put_agent(place: &Place, record: &Value) {
    use clarp_ports::kv::KeyValueEngine as _;
    clarp_store_sqlite::SqliteKeyValue
        .open(&place.root.join("data/fleet.db"))
        .unwrap()
        .put(
            "agent",
            record["agent_id"].as_str().unwrap(),
            &serde_json::to_vec(record).unwrap(),
        )
        .unwrap();
}

fn proc_metric(pid: u32, key: &str) -> usize {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<usize>().ok())
        .unwrap()
}

fn agent_thread_count(pid: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|comm| comm.starts_with("agent-"))
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn archived_agents_spawn_no_threads_at_startup_retire_on_archive_and_wake_lazily() {
    let place = Place::new("archived-dormant");
    drop(place.start());
    let work = place.root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    // Seed 60 historical archived agents and 2 active agents into fleet.db before startup.
    for i in 0..60 {
        let id = format!("arch-{i:04}");
        let session = format!("archived-{i:04}");
        put_agent(
            &place,
            &json!({
                "agent_id": id,
                "session": session,
                "persona": format!("Archived {i}"),
                "backend": "scripted",
                "cwd": work,
                "conversation_id": format!("conv-{id}"),
                "created_at_ms": 1_000 + i,
                "archived_at_ms": 2_000 + i,
            }),
        );
    }
    for i in 0..2 {
        let id = format!("live-{i:04}");
        let session = format!("active-{i:04}");
        put_agent(
            &place,
            &json!({
                "agent_id": id,
                "session": session,
                "persona": format!("Active {i}"),
                "backend": "scripted",
                "cwd": work,
                "conversation_id": format!("conv-{id}"),
                "created_at_ms": 3_000 + i,
            }),
        );
    }

    let host = place.start();
    let pid = host.process.id();

    // Startup must not spawn OS threads for the 60 archived agents.
    let total_threads = proc_metric(pid, "Threads:");
    let rss_kb = proc_metric(pid, "VmRSS:");
    let agent_threads = agent_thread_count(pid);
    eprintln!(
        "archived-dormant: after startup with 60 archived + 2 active: total_threads={total_threads}, agent_threads={agent_threads}, rss_kb={rss_kb}"
    );
    assert!(
        agent_threads <= 12,
        "expected no worker threads for 60 archived agents (only active + built-in janitors), got agent_threads={agent_threads} (total={total_threads})"
    );

    // Listing archived agents must not wake any dormant archived threads.
    let page = host.get("/agents/archived?limit=100");
    assert_eq!(page["total"], 60, "{page}");
    assert_eq!(page["agents"].as_array().unwrap().len(), 60, "{page}");
    let after_list_agent_threads = agent_thread_count(pid);
    assert_eq!(
        after_list_agent_threads, agent_threads,
        "GET /agents/archived must not wake dormant archived agents"
    );

    // Lazy read on one archived agent wakes just that one thread and serves /log cleanly.
    let log = host.get("/log?session=archived-0000&limit=10");
    assert!(log["turns"].is_array(), "{log}");
    assert_eq!(
        agent_thread_count(pid),
        agent_threads + 1,
        "reading /log on one archived agent should lazily wake exactly one worker thread"
    );

    // Archiving an active agent retires its worker thread promptly.
    let before_archive = agent_thread_count(pid);
    let archived = host.post(
        "/agent-archive",
        json!({"session": "active-0000", "archived": true}),
    );
    assert_eq!(archived["archived"], true, "{archived}");
    wait_for("archived agent worker thread to retire", || {
        agent_thread_count(pid) < before_archive
    });
    let after_archive = agent_thread_count(pid);
    assert_eq!(after_archive, before_archive - 1);

    // Restoring the archived agent wakes its worker thread again and accepts new messages.
    let restored = host.post(
        "/agent-archive",
        json!({"session": "active-0000", "archived": false}),
    );
    assert_eq!(restored["archived"], false, "{restored}");
    wait_for("restored agent worker thread to wake", || {
        agent_thread_count(pid) == before_archive
    });
    host.send("active-0000", "hello after restore", "restore-msg");
    wait_for("restored agent reply", || {
        let log = host.get("/log?session=active-0000&limit=10");
        log["turns"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["role"] == "assistant"))
    });
}

fn idle_agent_thread_count(pid: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|comm| comm.starts_with("agent-idle-"))
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn idle_active_agents_retire_after_window_and_wake_transparently() {
    let place = Place::new("active-idle-retire");
    drop(place.start());
    let work = place.root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    for i in 0..4 {
        let id = format!("idle-{i:04}");
        let session = format!("idle-{i:04}");
        put_agent(
            &place,
            &json!({
                "agent_id": id,
                "session": session,
                "persona": format!("Idle {i}"),
                "backend": "scripted",
                "cwd": work,
                "conversation_id": format!("conv-{id}"),
                "created_at_ms": 1_000 + i,
            }),
        );
    }

    let host = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "1")]);
    let pid = host.process.id();

    // Once idle past the 1s window, all 4 idle active agents retire their OS threads.
    wait_for("idle active agents to retire", || {
        idle_agent_thread_count(pid) == 0
    });

    // Listing active agents serves from the cached View without waking dormant threads.
    let list = host.get("/agents/snapshot");
    let count = list["agents"]
        .as_array()
        .map(|agents| {
            agents
                .iter()
                .filter(|a| {
                    a["session"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("idle-"))
                })
                .count()
        })
        .unwrap_or(0);
    assert_eq!(count, 4, "{list}");
    assert_eq!(
        idle_agent_thread_count(pid),
        0,
        "GET /agents/snapshot must not wake dormant idle active agents"
    );

    // Sending a message transparently wakes the dormant active agent and runs the turn.
    host.send("idle-0000", "hello after idle retire", "wake-msg");
    wait_for("woken active agent reply", || {
        let log = host.get("/log?session=idle-0000&limit=10");
        log["turns"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["role"] == "assistant"))
    });

    // After completing the turn and idling past the window, the thread retires again.
    wait_for("woken active agent to retire again", || {
        idle_agent_thread_count(pid) == 0
    });
}

#[test]
fn dormant_idle_agents_answer_queue_and_log_without_waking_and_retire_under_read_probes() {
    let place = Place::new("active-idle-probes");
    drop(place.start());
    let work = place.root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    put_agent(
        &place,
        &json!({
            "agent_id": "idle-0000",
            "session": "idle-0000",
            "persona": "Idle Probe",
            "backend": "scripted",
            "cwd": work,
            "conversation_id": "conv-idle-0000",
            "created_at_ms": 1_000,
        }),
    );

    let host = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "1")]);
    let pid = host.process.id();

    wait_for("idle active agent to retire", || {
        idle_agent_thread_count(pid) == 0
    });

    // Dormant read-only fast paths must answer /turn-queue and /log without waking a thread.
    let queue = host.get("/turn-queue?session=idle-0000");
    assert_eq!(queue["items"].as_array().map(Vec::len), Some(0), "{queue}");
    let log = host.get("/log?session=idle-0000&limit=10");
    assert!(log["turns"].is_array(), "{log}");
    assert_eq!(
        idle_agent_thread_count(pid),
        0,
        "GET /turn-queue and GET /log must not wake a dormant idle active agent"
    );

    // Wake the agent with a real turn, then keep polling read-only endpoints while idle:
    // read-only probes must not extend idle_retire_at and pin the worker thread awake.
    host.send("idle-0000", "hello under probes", "probe-msg");
    wait_for("woken agent reply", || {
        let log = host.get("/log?session=idle-0000&limit=10");
        log["turns"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["role"] == "assistant"))
    });
    wait_for(
        "idle agent to retire despite continuous read-only probes",
        || {
            let queue = host.get("/turn-queue?session=idle-0000");
            assert!(queue["items"].is_array(), "{queue}");
            let log = host.get("/log?session=idle-0000&limit=10");
            assert!(log["turns"].is_array(), "{log}");
            idle_agent_thread_count(pid) == 0
        },
    );
}

fn compact_agent_thread_count(pid: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|comm| comm.starts_with("agent-compact-"))
                .unwrap_or(false)
        })
        .count()
}

fn deterministic_incompressible_text(seed: u64, len: usize) -> String {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let ch = b'!' + ((state >> 33) % 90) as u8;
        out.push(ch as char);
    }
    out
}

#[test]
fn dormant_retirement_compacts_legacy_log_db_and_preserves_goals_ledger_and_artifacts() {
    use clarp_kernel::artifacts::{Artifact, Ctx as ArtifactCtx, Maker, New as NewArt};
    use clarp_kernel::goals::{Owner, World};
    use clarp_kernel::journal::kind;
    use clarp_ports::log::{LogEngine as _, NewItem};

    let place = Place::new("dormant-log-compact");
    drop(place.start());
    let work = place.root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    let agent_id = "compact-0000";
    let session = "compact-0000";
    put_agent(
        &place,
        &json!({
            "agent_id": agent_id,
            "session": session,
            "persona": "Compact Tester",
            "backend": "scripted",
            "cwd": work,
            "conversation_id": format!("conv-{agent_id}"),
            "created_at_ms": 1_000,
        }),
    );

    // Seed a realistic bloated log.db via Actor (goal checkpoints + documents + ledger events +
    // superseded artifact revisions + obsolete spool cursors), then convert it to legacy
    // auto_vacuum=NONE to mirror existing production logs.
    let agent_dir = place.root.join("data/agents").join(agent_id);
    let codecs = clarp_codec::standard_set("zstd").unwrap();
    let engine = clarp_store_sqlite::SqliteEngine::new();
    let profile = clarp_actor::Profile {
        agent_id: agent_id.to_string(),
        session: session.to_string(),
        conversation_id: format!("conv-{agent_id}"),
        dir: agent_dir.clone(),
        run_dir: place.root.join("data/run"),
        cwd: work.clone(),
        model: None,
        effort: None,
        told: None,
        tool_env: vec![],
        stop_grace_ms: 3_000,
        keep_spools: false,
        accounts: clarp_kernel::recovery::Accounts::None,
        epoch: "epoch-compact".to_string(),
        hides_coordination: true,
    };
    let backend = std::sync::Arc::new(clarp_backend::scripted::Scripted::echo());
    let log = engine.open(&agent_dir, codecs.clone()).unwrap();
    let (mut actor, _) = clarp_actor::Actor::open(profile, backend, log, 1_000).unwrap();

    let owner = Owner { agent_id, session };
    let mut seq_hex = 0u64;
    let mut next_hex = |bytes: usize| {
        seq_hex += 1;
        format!("{seq_hex:0width$x}", width = bytes * 2)
    };
    let mut now = 2_000_i64;
    let created = {
        let mut world = World {
            now_ms: now,
            native_session: "native-compact",
            queue_revision: 0,
            token_hex: &mut next_hex,
            has_job: &|_, _| false,
        };
        actor
            .goals()
            .create(
                owner,
                "compact-goal",
                "Compaction Parity Goal",
                &json!([{"title": "Verify parity"}]),
                Some(&json!({
                    "outcome": "Shrink log.db safely on dormant retirement",
                    "limits": "Zero data loss",
                    "criteria": ["Ledger intact", "Goals intact"],
                    "enroll": false
                })),
                &mut world,
            )
            .unwrap()
    };
    let plan_id = created.plan.plan_id.clone();
    actor
        .keep(
            &clarp_actor::Kept {
                goal: Some(&created),
                ..Default::default()
            },
            now,
        )
        .unwrap();

    // Two document revisions + 40 checkpoints.
    for doc_rev in 0..2_i64 {
        now += 50;
        let rev = actor.goals().plan(&plan_id).unwrap().revision;
        let change = {
            let mut world = World {
                now_ms: now,
                native_session: "native-compact",
                queue_revision: 0,
                token_hex: &mut next_hex,
                has_job: &|_, _| false,
            };
            actor
                .goals()
                .act(
                    &plan_id,
                    rev,
                    "document",
                    &json!({
                        "name": "spec",
                        "format": "markdown",
                        "content": format!("Spec v{doc_rev}"),
                        "reason": format!("rev {doc_rev}"),
                        "document_revision": doc_rev
                    }),
                    &mut world,
                )
                .unwrap()
        };
        actor
            .keep(
                &clarp_actor::Kept {
                    goal: Some(&change),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
    }
    for i in 0..40_i64 {
        now += 50;
        let rev = actor.goals().plan(&plan_id).unwrap().revision;
        let change = {
            let mut world = World {
                now_ms: now,
                native_session: "native-compact",
                queue_revision: 0,
                token_hex: &mut next_hex,
                has_job: &|_, _| false,
            };
            actor
                .goals()
                .act(
                    &plan_id,
                    rev,
                    "checkpoint",
                    &json!({
                        "progress": format!("Step {i} complete"),
                        "next_work": format!("Proceed to step {}", i + 1)
                    }),
                    &mut world,
                )
                .unwrap()
        };
        actor
            .keep(
                &clarp_actor::Kept {
                    goal: Some(&change),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
    }

    // 180 incompressible artifact revisions (~700 KiB after zstd) so pruning frees >70% of pages.
    let maker = Maker {
        agent_id,
        session,
        persona: "Compact Tester",
    };
    let mut art_id = String::new();
    for i in 0..180_u64 {
        now += 10;
        let media = actor.media().clone();
        let mut tok = |bytes: usize| next_hex(bytes);
        let mut ctx = ArtifactCtx {
            now_ms: now,
            token_hex: &mut tok,
            taken: &|_| false,
            published: &media,
            elsewhere: &|_| false,
            page: &|_| None,
        };
        let body = deterministic_incompressible_text(i + 1, 4_000);
        let art: Artifact = if i == 0 {
            let made = actor
                .artifacts()
                .create(
                    maker,
                    &NewArt {
                        kind: "document".into(),
                        title: "Live Report".into(),
                        summary: "v0".into(),
                        status: "ready".into(),
                        payload: Some(json!({"content": body})),
                        ..Default::default()
                    },
                    &mut ctx,
                )
                .unwrap();
            art_id = made.artifact.artifact_id.clone();
            made.artifact
        } else {
            let mut existing = actor.artifacts().any(&art_id).unwrap().clone();
            existing.summary = format!("v{i}");
            existing.updated_at = now;
            existing.payload.insert("content".into(), json!(body));
            existing
        };
        actor
            .keep(
                &clarp_actor::Kept {
                    artifacts: &[art],
                    ..Default::default()
                },
                now,
            )
            .unwrap();
    }
    drop(actor);

    // Append 250 historical spool cursors so kind=2 pruning also exercises end-to-end.
    let mut raw_log = engine.open(&agent_dir, codecs).unwrap();
    let cursors: Vec<NewItem> = (1..=250_u64)
        .map(|off| {
            NewItem::new(
                kind::SPOOL_CURSOR,
                now + off as i64,
                format!("{{\"turn\":1,\"offset\":{off}}}").into_bytes(),
            )
        })
        .collect();
    let last_seq_before = raw_log.append(&cursors).unwrap();
    drop(raw_log);

    // Switch seeded log.db to legacy auto_vacuum=NONE while keeping user_version=2.
    let db_path = agent_dir.join(clarp_store_sqlite::LOG_FILE);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "PRAGMA auto_vacuum=NONE;
         VACUUM;
         PRAGMA journal_mode=WAL;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    let pragma = |c: &rusqlite::Connection, name: &str| -> i64 {
        c.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .unwrap()
    };
    let pages_before = pragma(&conn, "page_count");
    let size_before = std::fs::metadata(&db_path).unwrap().len();
    assert_eq!(pragma(&conn, "auto_vacuum"), 0);
    assert_eq!(pragma(&conn, "user_version"), 2);
    drop(conn);

    // Start Host with fast idle retirement, wake compact-0000 with a real turn, record API views,
    // then let it retire to Dormant.
    let host = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "1")]);
    let pid = host.process.id();

    host.send(session, "hello before compact", "compact-wake-msg");
    wait_for("compact agent reply", || {
        let log = host.get(&format!("/log?session={session}&limit=10"));
        log["turns"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["role"] == "assistant"))
    });
    let plans_before = host.get(&format!("/task-plans?session={session}"));
    let ledger_before = host.get(&format!("/goal-ledger?plan_id={plan_id}&limit=500"));
    let artifacts_before = host.get(&format!("/artifacts?session={session}"));
    assert_eq!(plans_before["plans"].as_array().unwrap().len(), 1);
    assert!(
        ledger_before["events"].as_array().unwrap().len() >= 40,
        "{ledger_before}"
    );
    assert_eq!(artifacts_before["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(artifacts_before["artifacts"][0]["summary"], "v179");

    // Wait for the agent to retire to Dormant, which compacts & vacuums log.db off-locks.
    wait_for("compact agent to retire to dormant", || {
        compact_agent_thread_count(pid) == 0
    });

    // Verify on-disk SQLite shrinkage, auto_vacuum migration, unchanged user_version, and row counts.
    let ro =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(pragma(&ro, "auto_vacuum"), 2);
    assert_eq!(pragma(&ro, "user_version"), 2);
    let pages_after = pragma(&ro, "page_count");
    let size_after = std::fs::metadata(&db_path).unwrap().len();
    assert!(
        pages_after < pages_before / 2,
        "expected >50% page shrink on dormant retire (before={pages_before}, after={pages_after})"
    );
    assert!(
        size_after < size_before / 2,
        "expected >50% file size shrink on dormant retire (before={size_before}, after={size_after})"
    );
    let max_seq_after: u64 = ro
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM item", [], |r| {
            r.get::<_, i64>(0).map(|v| v as u64)
        })
        .unwrap();
    assert!(max_seq_after >= last_seq_before);
    let count_kind = |k: u16| -> i64 {
        ro.query_row(
            "SELECT COUNT(*) FROM item WHERE kind = ?1",
            [i64::from(k)],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        count_kind(kind::GOAL),
        1,
        "goal delta chain must collapse to 1 row"
    );
    assert_eq!(
        count_kind(kind::ARTIFACT),
        1,
        "superseded artifact rows must collapse to 1 row"
    );
    assert!(
        count_kind(kind::SPOOL_CURSOR) <= 16,
        "historical spool cursors must be pruned"
    );
    let ledger_next_rows: i64 = ro
        .query_row(
            "SELECT COUNT(*) FROM item WHERE kind = ?1 AND key = 'ledger/next'",
            [i64::from(kind::GOAL_LEDGER)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        ledger_next_rows, 1,
        "superseded ledger/next rows must be pruned"
    );
    drop(ro);

    // Cold-restart the Host to force full replay from the compacted log.db (zero RAM snapshot)
    // and assert 100% parity across goals, ledger pages, artifacts, and conversation log.
    drop(host);
    let restarted = place.start();
    let plans_after = restarted.get(&format!("/task-plans?session={session}"));
    let ledger_after = restarted.get(&format!("/goal-ledger?plan_id={plan_id}&limit=500"));
    let artifacts_after = restarted.get(&format!("/artifacts?session={session}"));
    let log_after = restarted.get(&format!("/log?session={session}&limit=20"));

    assert_eq!(
        plans_after["plans"][0]["plan_id"],
        plans_before["plans"][0]["plan_id"]
    );
    assert_eq!(
        plans_after["plans"][0]["revision"],
        plans_before["plans"][0]["revision"]
    );
    assert_eq!(
        plans_after["plans"][0]["goal"],
        plans_before["plans"][0]["goal"]
    );
    assert_eq!(
        plans_after["plans"][0]["ledger"],
        plans_before["plans"][0]["ledger"]
    );
    assert_eq!(ledger_after, ledger_before);
    assert_eq!(artifacts_after["artifacts"], artifacts_before["artifacts"]);
    assert!(
        log_after["turns"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["role"] == "assistant")),
        "{log_after}"
    );
}
