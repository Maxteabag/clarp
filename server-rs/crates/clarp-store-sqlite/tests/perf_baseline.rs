//! Reproducible storage performance benchmark suite for Clarp Rust Host.
//!
//! Run on the build machine (`ai-swarm`) via:
//! ```sh
//! buildbox-cargo /home/peter/GIT/clarp-worktrees/perf-srv-store/server-rs \
//!   test --release -p clarp-store-sqlite --test perf_baseline -- --ignored --nocapture
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::time::Instant;

use clarp_codec::standard_set;
use clarp_ports::kv::{KeyValueEngine, Write};
use clarp_ports::log::{Kinds, LogEngine, NewItem, Seq};
use clarp_store_sqlite::client_events::{Event, Query, Store as ClientEventStore};
use clarp_store_sqlite::search::{Asked, Mark, Row, SearchIndex, SearchReader, Whole};
use clarp_store_sqlite::{SqliteEngine, SqliteKeyValue};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "clarp-perf-baseline-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn report(name: &str, samples_ms: &mut [f64]) {
    samples_ms.sort_by(|a, b| a.total_cmp(b));
    let n = samples_ms.len().max(1);
    let p50 = samples_ms[n / 2];
    let p95 = samples_ms[((n as f64) * 0.95).min((n - 1) as f64) as usize];
    let mean = samples_ms.iter().sum::<f64>() / n as f64;
    let ops = if mean > 0.0 { 1000.0 / mean } else { 0.0 };
    println!("{name:46} | p50={p50:7.3}ms | p95={p95:7.3}ms | mean={mean:7.3}ms | {ops:9.1} ops/s");
}

#[test]
#[ignore = "Storage performance benchmark; run on build host with --release -- --ignored --nocapture"]
fn storage_baseline_suite() {
    let scratch = Scratch::new("suite");
    let codecs = standard_set("zstd").unwrap();
    let engine = SqliteEngine::new();

    // -------------------------------------------------------------------------
    // 1. Agent log.db: 5,000 items realistic kind mix + 500 artifacts
    // -------------------------------------------------------------------------
    let agent_dir = scratch.0.join("agent-main");
    let mut log = engine.open(&agent_dir, codecs.clone()).unwrap();

    // Realistic payload sizes matching a large production log.db
    let kinds_table: &[(u16, usize)] = &[
        (2, 37),     // SPOOL_CURSOR
        (2, 37),     // SPOOL_CURSOR
        (1, 105),    // AGENT_EVENT
        (1, 105),    // AGENT_EVENT
        (800, 2980), // GOAL_LEDGER
        (104, 777),  // IMPORTED
        (301, 460),  // PROVIDER_JOBS
        (102, 1106), // TOOL
        (111, 817),  // TOOL_USE
        (101, 324),  // REPLY
        (400, 6420), // GOAL
        (500, 321),  // ARTIFACT
        (100, 755),  // MESSAGE
        (110, 413),  // TURN_END
        (5, 9),      // QUEUE_SHOWN
    ];

    let mut seq_idx = 0usize;
    let make_items = |start: usize, count: usize| -> Vec<NewItem> {
        (0..count)
            .map(|i| {
                let id = start + i;
                let (kind, sz) = if id.is_multiple_of(10) && id < 5_000 {
                    (500u16, 420usize) // 500 artifacts guaranteed
                } else {
                    kinds_table[id % kinds_table.len()]
                };
                let mut body = format!(r#"{{"id":"item-{id}","kind":{kind},"d":""#).into_bytes();
                if body.len() + 2 < sz {
                    body.resize(sz - 2, b'a' + (id % 26) as u8);
                }
                body.extend_from_slice(b"\"}");
                let mut item = NewItem::new(kind, 1_700_000_000_000 + id as i64 * 10, body)
                    .in_turn((id / 25) as u64);
                if matches!(kind, 100 | 101 | 102 | 110 | 400 | 500 | 800) {
                    item = item.keyed(format!("k-{kind}-{id}"));
                }
                item
            })
            .collect()
    };

    // 1a. Batch append 5,000 items (100 batches of 50)
    let mut batch_append_ms = Vec::with_capacity(100);
    for _ in 0..100 {
        let items = make_items(seq_idx, 50);
        seq_idx += 50;
        let t0 = Instant::now();
        log.append(&items).unwrap();
        batch_append_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("log.db batch append (50 items)", &mut batch_append_ms);

    // 1b. Small SpoolChanged-style append (3 items x 50)
    let mut small_append_ms = Vec::with_capacity(50);
    for _ in 0..50 {
        let items = make_items(seq_idx, 3);
        seq_idx += 3;
        let t0 = Instant::now();
        log.append(&items).unwrap();
        small_append_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("log.db SpoolChanged append (3 items)", &mut small_append_ms);

    // 1c. Paged reads (ROWS tail 100, ARTIFACT indexed 500, TEAM_EFFECT missing 0 rows,
    //     SPOOL_CURSOR latest 1, indexed AGENT_EVENT replay)
    let mut rows_tail_ms = Vec::with_capacity(50);
    for _ in 0..50 {
        let t0 = Instant::now();
        let got = log
            .read_before(Seq::MAX, Kinds::range(100, 105), 100)
            .unwrap();
        assert!(!got.is_empty());
        rows_tail_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("log.db read_before ROWS (limit 100)", &mut rows_tail_ms);

    let mut team_ms = Vec::with_capacity(50);
    for _ in 0..50 {
        let t0 = Instant::now();
        let got = log.read_before(Seq::MAX, Kinds::only(903), 1).unwrap();
        assert!(got.is_empty());
        team_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("log.db read_before TEAM_EFFECT (0 rows)", &mut team_ms);

    let mut cursor_ms = Vec::with_capacity(50);
    for _ in 0..50 {
        let t0 = Instant::now();
        let got = log.read_before(Seq::MAX, Kinds::only(2), 1).unwrap();
        assert_eq!(got.len(), 1);
        cursor_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("log.db read_before SPOOL_CURSOR (latest 1)", &mut cursor_ms);

    let mut art_ms = Vec::with_capacity(30);
    for _ in 0..30 {
        let t0 = Instant::now();
        let got = log.read_after(0, Kinds::only(500), 2_000).unwrap();
        assert!(got.len() >= 500);
        art_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("log.db read_after ARTIFACT only (500 rows)", &mut art_ms);

    let mut events_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let mut after = 0;
        let mut total = 0usize;
        loop {
            let page = log.read_after(after, Kinds::only(1), 1_000).unwrap();
            let Some(last) = page.last() else { break };
            after = last.seq;
            total += page.len();
            if page.len() < 1_000 {
                break;
            }
        }
        assert!(total > 100);
        events_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("log.db indexed AGENT_EVENT replay (5k DB)", &mut events_ms);

    // -------------------------------------------------------------------------
    // 2. Codec microbenchmark (Zstd compress + decompress 1,000 realistic items)
    // -------------------------------------------------------------------------
    let sample_items = make_items(0, 1_000);
    let mut enc_ms = Vec::with_capacity(20);
    let mut encoded = Vec::with_capacity(1_000);
    for iter in 0..20 {
        let t0 = Instant::now();
        for item in &sample_items {
            let pair = codecs.encode(&item.body).unwrap();
            if iter == 0 {
                encoded.push(pair);
            }
        }
        enc_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("codec encode 1,000 realistic items", &mut enc_ms);

    let mut dec_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        for (tag, blob) in &encoded {
            let _ = codecs.decode(*tag, blob).unwrap();
        }
        dec_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("codec decode 1,000 realistic items", &mut dec_ms);

    // -------------------------------------------------------------------------
    // 3. Fleet-scale FTS5 Search: 50 agents x 500 rows = 25,000 rows
    // -------------------------------------------------------------------------
    let search_path = scratch.0.join("search.db");
    let (mut idx, _) = SearchIndex::open(&search_path).unwrap();
    let vocab = [
        "the", "and", "to", "clarp", "sqlite", "oslo", "meeting", "agent", "latency", "deploy",
        "rust", "swift", "cache", "journal", "artifact", "goal", "search", "stream", "token",
        "voice",
    ];
    let mut all_agents = Vec::with_capacity(50);
    let mut apply_ms = Vec::with_capacity(50);
    let mut row_num = 1u64;
    for a in 0..50 {
        let aid = format!("agent-{a:03}");
        all_agents.push(aid.clone());
        let rows: Vec<Row> = (0..500)
            .map(|r| {
                let mut text = String::with_capacity(256);
                for w in 0..30 {
                    text.push_str(vocab[(a * 7 + r * 3 + w * 5) % vocab.len()]);
                    text.push(' ');
                }
                if r == 250 && a == 25 {
                    text.push_str("zanzibarunique ");
                }
                let ts = 1_700_000_000_000 + (row_num as i64) * 10;
                let rev = row_num;
                row_num += 1;
                Row {
                    row_id: format!("r-{r}"),
                    role: "assistant".to_string(),
                    ts_ms: ts,
                    revision: rev,
                    text,
                }
            })
            .collect();
        let mark = Mark {
            revision: row_num,
            begins_after: 0,
            older_than: Some("r-0".to_string()),
            complete: true,
        };
        let t0 = Instant::now();
        idx.apply(&aid, &rows, &mark).unwrap();
        apply_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("search.db apply (500 rows/agent, 50 agents)", &mut apply_ms);

    let single = vec!["agent-025".to_string()];
    let mut inchat_ms = Vec::with_capacity(30);
    for _ in 0..30 {
        let t0 = Instant::now();
        let reader = SearchReader::open(&search_path).unwrap().unwrap();
        let found = reader
            .search(Asked {
                words: "the",
                agents: &single,
                limit: 20,
                before: None,
                whole: Whole::Positions,
            })
            .unwrap();
        assert!(!found.hits.is_empty());
        inchat_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("search.db in-chat 'the' + positions (cold)", &mut inchat_ms);

    let mut global_ms = Vec::with_capacity(30);
    for _ in 0..30 {
        let t0 = Instant::now();
        let reader = SearchReader::open(&search_path).unwrap().unwrap();
        let found = reader
            .search(Asked {
                words: "clarp sqlite",
                agents: &all_agents,
                limit: 20,
                before: None,
                whole: Whole::Not,
            })
            .unwrap();
        assert!(!found.hits.is_empty());
        global_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report(
        "search.db global 'clarp sqlite' (50 agents)",
        &mut global_ms,
    );

    // -------------------------------------------------------------------------
    // 4. fleet.db KV (50 agents + 5,000 usage rows) & client_events.sqlite
    // -------------------------------------------------------------------------
    let kv_path = scratch.0.join("fleet.db");
    let mut kv = SqliteKeyValue::new().open(&kv_path).unwrap();
    let mut writes: Vec<Write> = Vec::with_capacity(5_050);
    for a in 0..50 {
        writes.push((
            "agent".to_string(),
            format!("agent-{a:03}"),
            Some(format!(r#"{{"agent_id":"agent-{a:03}","session":"s-{a}"}}"#).into_bytes()),
        ));
    }
    for u in 0..5_000 {
        writes.push((
            "kept.used".to_string(),
            format!("{:013}-agent-000-{u}", 1_700_000_000_000i64 + u as i64),
            Some(br#"{"tool":"codex","in":1000,"out":500,"at_ms":1700000000000}"#.to_vec()),
        ));
    }
    kv.put_together(&writes).unwrap();

    let mut kv_list_ms = Vec::with_capacity(30);
    for _ in 0..30 {
        let t0 = Instant::now();
        let rows = kv.list("kept.used").unwrap();
        assert_eq!(rows.len(), 5_000);
        kv_list_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("fleet.db list('kept.used', 5,000 rows)", &mut kv_list_ms);

    let mut kv_put_ms = Vec::with_capacity(40);
    for i in 0..40 {
        let t0 = Instant::now();
        kv.put("kept.used", &format!("new-{i}"), b"{}").unwrap();
        kv_put_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("fleet.db single put()", &mut kv_put_ms);

    let mut kv_batch_del_ms = Vec::with_capacity(10);
    for round in 0..10 {
        let deletes: Vec<Write> = (0..200)
            .map(|i| {
                let idx = round * 200 + i;
                (
                    "kept.used".to_string(),
                    format!("{:013}-agent-000-{idx}", 1_700_000_000_000i64 + idx as i64),
                    None,
                )
            })
            .collect();
        let t0 = Instant::now();
        kv.put_together(&deletes).unwrap();
        kv_batch_del_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("fleet.db batched delete (200 rows)", &mut kv_batch_del_ms);

    let ce_path = scratch.0.join("client-events.sqlite");
    let mut ce = ClientEventStore::open(&ce_path).unwrap();
    let now = 1_700_000_000_000i64;
    let seed_batch: Vec<Event> = (0..5_000)
        .map(|i| Event {
            received_at: now - i * 10,
            device: format!("dev-{}", i % 3),
            client: "ios".into(),
            client_build: "1.0".into(),
            client_contract: Some(170),
            server_id: "srv".into(),
            event: "tick".into(),
            level: "info".into(),
            detail: Some("{\"x\":12345}".into()),
            trace_id: None,
            kept: true,
        })
        .collect();
    ce.record(&seed_batch, "dev-0", now).unwrap();

    let mut ce_rec_ms = Vec::with_capacity(30);
    for i in 0..30 {
        let one = [Event {
            received_at: now + i,
            device: "dev-0".into(),
            client: "ios".into(),
            client_build: "1.0".into(),
            client_contract: Some(170),
            server_id: "srv".into(),
            event: "tick".into(),
            level: "info".into(),
            detail: Some("{\"x\":1}".into()),
            trace_id: None,
            kept: false,
        }];
        let t0 = Instant::now();
        ce.record(&one, "dev-0", now + i).unwrap();
        ce_rec_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report("client_events record() (5k existing rows)", &mut ce_rec_ms);

    let query = Query {
        device: Some("dev-0".into()),
        since_ms: None,
        level: None,
        event: None,
        limit: 100,
    };
    let mut ce_read_ms = Vec::with_capacity(30);
    for _ in 0..30 {
        let t0 = Instant::now();
        let rows = ce.read(&query, now + 100).unwrap();
        assert!(!rows.is_empty());
        ce_read_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    report(
        "client_events read() (limit 100, no prune)",
        &mut ce_read_ms,
    );
}
