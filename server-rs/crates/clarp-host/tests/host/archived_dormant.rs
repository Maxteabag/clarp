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
