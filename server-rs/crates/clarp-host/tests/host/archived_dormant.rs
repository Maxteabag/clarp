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

fn slim_agent_thread_count(pid: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|comm| comm.starts_with("agent-slim-"))
                .unwrap_or(false)
        })
        .count()
}

fn strip_volatile_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("server_now");
            map.remove("generated_at");
            for v in map.values_mut() {
                strip_volatile_fields(v);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_volatile_fields(item);
            }
        }
        _ => {}
    }
}

#[test]
fn dormant_slim_boot_view_shrinks_goals_and_preserves_full_api_parity() {
    use clarp_ports::log::LogEngine as _;

    let place = Place::new("dormant-slim-bootview");
    drop(place.start());
    let work = place.root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    let agent_id = "slim-0000";
    let session = "slim-0000";
    put_agent(
        &place,
        &json!({
            "agent_id": agent_id,
            "session": session,
            "persona": "Slim Tester",
            "backend": "scripted",
            "cwd": work,
            "conversation_id": format!("conv-{agent_id}"),
            "created_at_ms": 1_000,
        }),
    );

    // Start Host with long idle retirement while seeding multi-plan + multi-document goal state.
    let host = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "120")]);

    // Plan 1: completed durable goal with 60 checkpoints, large step details, and 4 large documents.
    let created1 = goal(
        &host,
        &work,
        &[
            "goal",
            session,
            "done-plan",
            "Completed Multi-Doc Goal",
            &json!([
                {"id": "build", "title": "Build core engine", "detail": "D".repeat(1_200)},
                {"id": "ship", "title": "Ship release", "detail": "S".repeat(1_200)},
            ])
            .to_string(),
            &json!({
                "outcome": format!("Deliver complete slimmed architecture {}", "O".repeat(220)),
                "limits": format!("Preserve rollback compatibility {}", "L".repeat(220)),
                "criteria": ["All parity checks green", "RAM drops by >=80%"],
                "enroll": false,
            })
            .to_string(),
        ],
    );
    let p1 = created1["plan_id"].as_str().unwrap().to_string();
    let mut rev1 = created1["revision"].as_i64().unwrap();
    for i in 0..60_i64 {
        let out = goal(
            &host,
            &work,
            &[
                "checkpoint",
                &p1,
                &rev1.to_string(),
                &json!({
                    "progress": format!("Completed milestone {i}: {}", "P".repeat(600)),
                    "next_work": format!("Continue milestone {}: {}", i + 1, "N".repeat(400)),
                })
                .to_string(),
            ],
        );
        rev1 = out["revision"].as_i64().unwrap();
    }
    for doc_rev in 0..4_i64 {
        let out = goal(
            &host,
            &work,
            &[
                "document",
                &p1,
                &rev1.to_string(),
                &json!({
                    "name": "spec",
                    "format": "markdown",
                    "content": format!("# Spec v{doc_rev}\n{}", "B".repeat(12_000)),
                    "reason": format!("spec rev {doc_rev}"),
                    "document_revision": doc_rev,
                })
                .to_string(),
            ],
        );
        rev1 = out["revision"].as_i64().unwrap();
    }
    for step in ["build", "ship"] {
        let out = goal(
            &host,
            &work,
            &["step", &p1, &rev1.to_string(), step, "completed", "done"],
        );
        rev1 = out["revision"].as_i64().unwrap();
    }
    let out = goal(
        &host,
        &work,
        &[
            "checkpoint",
            &p1,
            &rev1.to_string(),
            &json!({
                "progress": "Ready to complete",
                "next_work": "Complete",
                "evidence": {
                    "criterion-1": "All tests green",
                    "criterion-2": "Measured >=85% smaller",
                },
            })
            .to_string(),
        ],
    );
    rev1 = out["revision"].as_i64().unwrap();
    let _ = goal(&host, &work, &["complete", &p1, &rev1.to_string()]);

    // Plan 2: paused durable goal with 40 checkpoints and 3 large documents.
    let created2 = goal(
        &host,
        &work,
        &[
            "goal",
            session,
            "paused-plan",
            "Paused Multi-Doc Goal",
            &json!([
                {"id": "audit", "title": "Audit consumers", "detail": "A".repeat(1_000)},
            ])
            .to_string(),
            &json!({
                "outcome": "Keep paused plan lightweight in boot-view",
                "limits": "No lost documents",
                "criteria": ["Documents readable lazily"],
                "enroll": false,
            })
            .to_string(),
        ],
    );
    let p2 = created2["plan_id"].as_str().unwrap().to_string();
    let mut rev2 = created2["revision"].as_i64().unwrap();
    for i in 0..40_i64 {
        let out = goal(
            &host,
            &work,
            &[
                "checkpoint",
                &p2,
                &rev2.to_string(),
                &json!({
                    "progress": format!("Paused step {i}: {}", "X".repeat(500)),
                    "next_work": format!("Wait step {}", i + 1),
                })
                .to_string(),
            ],
        );
        rev2 = out["revision"].as_i64().unwrap();
    }
    for doc_rev in 0..3_i64 {
        let out = goal(
            &host,
            &work,
            &[
                "document",
                &p2,
                &rev2.to_string(),
                &json!({
                    "name": "notes",
                    "format": "markdown",
                    "content": format!("# Notes v{doc_rev}\n{}", "M".repeat(10_000)),
                    "reason": format!("notes rev {doc_rev}"),
                    "document_revision": doc_rev,
                })
                .to_string(),
            ],
        );
        rev2 = out["revision"].as_i64().unwrap();
    }
    let _ = goal(
        &host,
        &work,
        &[
            "pause",
            &p2,
            &rev2.to_string(),
            &json!({"reason": "paused for review"}).to_string(),
        ],
    );

    // Capture full running baselines across every consumer endpoint.
    let mut artifacts_default_before = host.get(&format!("/artifacts?session={session}"));
    let mut artifacts_summary_before = host.get(&format!(
        "/artifacts?session={session}&representation=summary-v1"
    ));
    let mut artifacts_full_before = host.get(&format!("/artifacts?session={session}&full=1"));
    let mut artifacts_flat_before = host.get(&format!(
        "/artifacts?session={session}&representation=flat-v1"
    ));
    let plan1_art_id = artifacts_default_before["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["type"] == "plan" && a["reference_id"] == p1)
        .unwrap()["artifact_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut artifact_single_before = host.get(&format!("/artifacts/{plan1_art_id}"));
    let mut intentions_before = host.get("/intentions");
    let mut task_plan_before = host.get(&format!("/task-plan?session={session}"));
    let mut task_plans_before = host.get(&format!("/task-plans?session={session}"));
    let doc_p1_latest_before = host.get(&format!("/task-plan/document?plan_id={p1}&name=spec"));
    let doc_p1_rev1_before = host.get(&format!(
        "/task-plan/document?plan_id={p1}&name=spec&revision=1"
    ));
    let doc_p2_latest_before = host.get(&format!("/task-plan/document?plan_id={p2}&name=notes"));
    let mut cli_get_before = goal(&host, &work, &["get", &p1]);
    let cli_read_before = goal(&host, &work, &["read", &p1, "spec"]);

    for val in [
        &mut artifacts_default_before,
        &mut artifacts_summary_before,
        &mut artifacts_full_before,
        &mut artifacts_flat_before,
        &mut artifact_single_before,
        &mut intentions_before,
        &mut task_plan_before,
        &mut task_plans_before,
        &mut cli_get_before,
    ] {
        strip_volatile_fields(val);
    }
    if let Some(obj) = intentions_before.as_object_mut() {
        obj.remove("updated_at");
    }
    drop(host);
    let agent_dir = place.root.join("data/agents").join(agent_id);
    let boot_view_path = agent_dir.join("boot-view.json");
    let _ = std::fs::remove_file(&boot_view_path);
    let host_retire = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "1")]);
    let pid_retire = host_retire.process.id();
    wait_for(
        "slim agent to retire and write slim v2 boot-view.json",
        || {
            slim_agent_thread_count(pid_retire) == 0
                && std::fs::read(&boot_view_path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|v| {
                        v["version"] == 2
                            && v["goals"]["plans"].get(&p1).is_some()
                            && v["goals"]["plans"].get(&p2).is_some()
                    })
        },
    );

    let v2_bytes = std::fs::read(&boot_view_path).unwrap();
    let v2_json: Value = serde_json::from_slice(&v2_bytes).unwrap();
    assert_eq!(v2_json["version"], 2, "expected boot-view v2");
    assert_eq!(v2_json["goals"]["documents"], json!([]));
    assert_eq!(v2_json["goals"]["documents_dehydrated"], json!(true));
    for pid in [&p1, &p2] {
        let p = &v2_json["goals"]["plans"][pid];
        assert_eq!(p["dehydrated"], json!(true));
        assert_eq!(p["goal"]["history"], json!([]));
        assert!(
            p["goal"]["history_summary"]["digest"]
                .as_str()
                .is_some_and(|d| d.starts_with("h1:")),
            "{p}"
        );
    }

    // Cold-restart from slim v2 boot-view.json: agent must stay dormant on hot fleet reads with
    // 100% exact API parity.
    drop(host_retire);
    let host2 = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "1")]);
    let pid2 = host2.process.id();
    wait_for("fast-booted slim agent view ready", || {
        let arts = host2.get(&format!(
            "/artifacts?session={session}&representation=summary-v1"
        ));
        arts["artifacts"]
            .as_array()
            .is_some_and(|rows| rows.len() >= 2)
    });
    assert_eq!(
        slim_agent_thread_count(pid2),
        0,
        "agent should fast-park directly from slim v2 boot-view.json"
    );

    let snap = host2.get("/agents/snapshot");
    assert!(
        snap["agents"]
            .as_array()
            .is_some_and(|a| a.iter().any(|row| row["session"] == session)),
        "{snap}"
    );
    let mut artifacts_default_dormant = host2.get(&format!("/artifacts?session={session}"));
    let mut artifacts_summary_dormant = host2.get(&format!(
        "/artifacts?session={session}&representation=summary-v1"
    ));
    let mut intentions_dormant = host2.get("/intentions");
    for val in [
        &mut artifacts_default_dormant,
        &mut artifacts_summary_dormant,
        &mut intentions_dormant,
    ] {
        strip_volatile_fields(val);
    }
    if let Some(obj) = intentions_dormant.as_object_mut() {
        obj.remove("updated_at");
    }
    assert_eq!(
        slim_agent_thread_count(pid2),
        0,
        "hot fleet reads (/agents/snapshot, /artifacts, /intentions) must not wake dormant agent"
    );
    assert_eq!(artifacts_default_dormant, artifacts_default_before);
    assert_eq!(artifacts_summary_dormant, artifacts_summary_before);
    assert_eq!(intentions_dormant, intentions_before);

    // Lazy hydration endpoints must transparently hydrate and return 100% exact parity.
    let doc_p1_latest_after = host2.get(&format!("/task-plan/document?plan_id={p1}&name=spec"));
    let doc_p1_rev1_after = host2.get(&format!(
        "/task-plan/document?plan_id={p1}&name=spec&revision=1"
    ));
    let doc_p2_latest_after = host2.get(&format!("/task-plan/document?plan_id={p2}&name=notes"));
    assert_eq!(doc_p1_latest_after, doc_p1_latest_before);
    assert_eq!(doc_p1_rev1_after, doc_p1_rev1_before);
    assert_eq!(doc_p2_latest_after, doc_p2_latest_before);

    wait_for("slim agent to re-retire after document read", || {
        slim_agent_thread_count(pid2) == 0
    });
    let mut task_plan_after = host2.get(&format!("/task-plan?session={session}"));
    strip_volatile_fields(&mut task_plan_after);
    assert_eq!(task_plan_after, task_plan_before);

    wait_for("slim agent to re-retire after /task-plan", || {
        slim_agent_thread_count(pid2) == 0
    });
    let mut task_plans_after = host2.get(&format!("/task-plans?session={session}"));
    strip_volatile_fields(&mut task_plans_after);
    assert_eq!(task_plans_after, task_plans_before);

    wait_for("slim agent to re-retire after /task-plans", || {
        slim_agent_thread_count(pid2) == 0
    });
    let mut artifact_single_after = host2.get(&format!("/artifacts/{plan1_art_id}"));
    strip_volatile_fields(&mut artifact_single_after);
    assert_eq!(artifact_single_after, artifact_single_before);

    wait_for("slim agent to re-retire after /artifacts/:id", || {
        slim_agent_thread_count(pid2) == 0
    });
    let mut artifacts_full_after = host2.get(&format!("/artifacts?session={session}&full=1"));
    let mut artifacts_flat_after = host2.get(&format!(
        "/artifacts?session={session}&representation=flat-v1"
    ));
    strip_volatile_fields(&mut artifacts_full_after);
    strip_volatile_fields(&mut artifacts_flat_after);
    assert_eq!(artifacts_full_after, artifacts_full_before);
    assert_eq!(artifacts_flat_after, artifacts_flat_before);

    wait_for("slim agent to re-retire after full artifacts", || {
        slim_agent_thread_count(pid2) == 0
    });
    let mut cli_get_after = goal(&host2, &work, &["get", &p1]);
    strip_volatile_fields(&mut cli_get_after);
    let cli_read_after = goal(&host2, &work, &["read", &p1, "spec"]);
    assert_eq!(cli_get_after, cli_get_before);
    assert_eq!(cli_read_after, cli_read_before);

    // Synthesize a legacy v1 boot-view.json containing the full unslimmed GoalBookSnapshot,
    // verify >=80% size savings of v2 vs v1, and confirm Host auto-upgrades v1 -> slim v2 on boot
    // without waking the agent.
    drop(host2);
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
        epoch: "epoch-v1-check".to_string(),
        hides_coordination: true,
    };
    let log = engine.open(&agent_dir, codecs).unwrap();
    let (actor, _) = clarp_actor::Actor::open(
        profile,
        std::sync::Arc::new(clarp_backend::scripted::Scripted::echo()),
        log,
        9_000,
    )
    .unwrap();
    let full_goals_snap = serde_json::to_value(actor.goals().to_snapshot()).unwrap();
    drop(actor);

    let file_sig = |path: &std::path::Path| -> Value {
        let meta = std::fs::metadata(path).unwrap();
        let mtime_ns = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i128;
        json!({ "len": meta.len(), "mtime_ns": mtime_ns })
    };
    let wal_path = agent_dir.join("log.db-wal");
    let wal_sig = match std::fs::metadata(&wal_path) {
        Ok(meta) if meta.len() > 0 => Some(file_sig(&wal_path)),
        _ => None,
    };
    let current_stamp = json!({
        "log": file_sig(&agent_dir.join("log.db")),
        "wal": wal_sig,
    });

    let mut legacy_v1 = v2_json.clone();
    legacy_v1["version"] = json!(1);
    legacy_v1["stamp"] = current_stamp;
    legacy_v1["goals"] = full_goals_snap;
    let v1_bytes = serde_json::to_vec(&legacy_v1).unwrap();
    let v1_goals_len = serde_json::to_vec(&legacy_v1["goals"]).unwrap().len();
    let v2_goals_len = serde_json::to_vec(&v2_json["goals"]).unwrap().len();
    assert!(
        v2_goals_len * 5 <= v1_goals_len,
        "expected >=80% reduction in boot-view goals: v1={v1_goals_len} B, v2={v2_goals_len} B"
    );
    assert!(
        v2_bytes.len() * 5 <= v1_bytes.len(),
        "expected >=80% reduction in total boot-view.json: v1={} B, v2={} B",
        v1_bytes.len(),
        v2_bytes.len()
    );
    std::fs::write(&boot_view_path, &v1_bytes).unwrap();

    let host3 = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "1")]);
    let pid3 = host3.process.id();
    wait_for("legacy v1 boot-view.json auto-upgraded to v2", || {
        std::fs::read(&boot_view_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|v| v["version"] == 2)
    });
    assert_eq!(
        slim_agent_thread_count(pid3),
        0,
        "legacy v1 boot-view.json should fast-park cleanly without waking a worker thread"
    );
    let upgraded_bytes = std::fs::read(&boot_view_path).unwrap();
    let upgraded_json: Value = serde_json::from_slice(&upgraded_bytes).unwrap();
    assert_eq!(
        upgraded_json["version"], 2,
        "legacy v1 boot-view.json must be auto-upgraded to slim v2 on disk"
    );
    assert!(
        upgraded_bytes.len() * 5 <= v1_bytes.len(),
        "upgraded boot-view.json must shrink >=80%: v1={} B, upgraded={} B",
        v1_bytes.len(),
        upgraded_bytes.len()
    );
    let mut summary_after_v1 = host3.get(&format!(
        "/artifacts?session={session}&representation=summary-v1"
    ));
    strip_volatile_fields(&mut summary_after_v1);
    assert_eq!(summary_after_v1, artifacts_summary_before);
    assert_eq!(slim_agent_thread_count(pid3), 0);

    // Unrecognized future version (rollback compatibility check): Host must ignore it cleanly,
    // regenerate slim v2 from log.db, and keep serving full plans and documents.
    drop(host3);
    let mut future_cache = upgraded_json;
    future_cache["version"] = json!(99);
    std::fs::write(&boot_view_path, serde_json::to_vec(&future_cache).unwrap()).unwrap();

    let host4 = place.start_in("", &[], &[("CLARP_ACTIVE_IDLE_RETIRE_SECS", "1")]);
    let pid4 = host4.process.id();
    wait_for("boot-view regenerated as v2 after unknown version", || {
        slim_agent_thread_count(pid4) == 0
            && std::fs::read(&boot_view_path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|v| v["version"] == 2)
    });
    let regen_json: Value =
        serde_json::from_slice(&std::fs::read(&boot_view_path).unwrap()).unwrap();
    assert_eq!(regen_json["version"], 2);
    assert_eq!(
        host4.get(&format!("/task-plan/document?plan_id={p1}&name=spec")),
        doc_p1_latest_before
    );
}
