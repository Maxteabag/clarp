//! Issue 848: non-blocking WAL reads for awake `/log` (`tail`, `after`, `before`, `delivery`)
//! and fleet `Kept` / `Listed` queries while a 1.5 s commit (`Send`, `SpoolChanged`, `Keep`) is
//! in flight under `CLARP_TEST_APPEND_DELAY_MS=1500` (no disk throttles).

use super::*;

/// Stand-in Codex lane tool:
/// - `[fast]` turns reply `ALPHA` immediately and finish.
/// - `[gate]` turns write `started`, wait for `release`, then reply `BETA` and finish.
const CODEX_STANDIN: &str = r#"#!/usr/bin/env python3
import json
from pathlib import Path
import sys
import threading
import time

root = Path(__file__).resolve().parent
thread = "wal-thread-848"
lock = threading.Lock()
count = 0

def emit(value):
    with lock:
        print(json.dumps(value), flush=True)

def notify(method, **fields):
    emit({"method": method, "params": {"threadId": thread, **fields}})

def wait_for(name):
    end = time.monotonic() + 60
    while not (root / name).exists() and time.monotonic() < end:
        time.sleep(0.02)

def run_turn(turn_id, text):
    if "[gate]" in text:
        (root / "started").write_text(turn_id)
        wait_for("release")
        reply = "BETA"
    else:
        reply = "ALPHA"
    notify("item/completed", turnId=turn_id, item={
        "id": "a-" + turn_id, "type": "agentMessage", "text": reply})
    notify("turn/completed", turn={"id": turn_id, "status": "completed"})

for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    params = request.get("params", {})
    if method == "initialized":
        continue
    request_id = request["id"]
    result = {}
    after = None
    if method == "initialize":
        pass
    elif method in ("thread/start", "thread/resume"):
        result = {"thread": {"id": thread}}
    elif method == "turn/start":
        text = params["input"][0]["text"]
        count += 1
        turn_id = f"t{count}"
        result = {"turn": {"id": turn_id}}
        def after():
            notify("turn/started", turn={"id": turn_id})
            threading.Thread(target=run_turn, args=(turn_id, text), daemon=True).start()
    elif method == "thread/backgroundTerminals/clean":
        pass
    else:
        raise SystemExit("unexpected " + method)
    emit({"id": request_id, "result": result})
    if after:
        after()
"#;

const DELAY_MS: u64 = 1_500;
const READ_BUDGET_MS: u128 = 300;

fn timed_get(address: &str, token: &str, path: &str) -> (Duration, u16, Value) {
    let started = Instant::now();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let authorization = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{authorization}\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let elapsed = started.elapsed();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in: {head}"));
    (elapsed, status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn timed_post(address: &str, token: &str, path: &str, body: &Value) -> (Duration, u16, Value) {
    let started = Instant::now();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let payload = body.to_string();
    let authorization = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{authorization}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let elapsed = started.elapsed();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in: {head}"));
    (elapsed, status, serde_json::from_str(body).unwrap_or(Value::Null))
}

#[test]
fn issue_848_awake_log_and_fleet_reads_do_not_block_behind_slow_commits() {
    let place = Place::new("issue-848-wal-reads");
    let _lanes = codex_chat_lane::Lanes(place.root.clone());
    let codex = place.root.join("codex");
    program(&codex, CODEX_STANDIN);
    let config = place.root.join("config");
    std::fs::create_dir_all(config.join("clarp-host")).unwrap();
    std::fs::write(
        config.join("clarp-host/config.toml"),
        "codex_chat_lane = true\ncodex_lane_idle_minutes = 15\n",
    )
    .unwrap();
    let delay_ms = DELAY_MS.to_string();
    let world = [
        ("CLARP_CODEX_PROGRAM", codex.to_str().unwrap()),
        ("XDG_CONFIG_HOME", config.to_str().unwrap()),
        ("CLARP_TEST_APPEND_DELAY_MS", delay_ms.as_str()),
        ("CLARP_ACTIVE_IDLE_RETIRE_SECS", "0"),
    ];
    let host = place.start_in("", &[], &world);
    let made = host.post(
        "/agents",
        json!({"name": "WalReader", "session": "wal-agent", "backend": "codex"}),
    );
    assert_eq!(made["session"], "wal-agent", "{made}");

    // Seed turn 1 so the agent is awake with committed user + assistant rows and a delivery entry.
    let (status, first_send) = host.ask(
        "POST",
        "/send",
        Some(&json!({
            "session": "wal-agent",
            "text": "[fast] hello",
            "client_msg_id": "m1",
            "trace_id": "trace-m1",
        })),
    );
    assert_eq!(status, 200, "{first_send}");
    wait_long(&host, "wal-agent", "first turn reply ALPHA", || {
        host.conversation("wal-agent")
            .iter()
            .any(|(role, text)| role == "assistant" && text == "ALPHA")
    });

    let baseline = host.get("/log?session=wal-agent&limit=40");
    let baseline_turns = baseline["turns"].as_array().unwrap();
    let user_row = baseline_turns
        .iter()
        .find(|row| row["id"] == "u-m1")
        .expect("u-m1 committed");
    let after_rev = user_row["revision"].as_u64().expect("u-m1 revision");
    let alpha_row = baseline_turns
        .iter()
        .find(|row| row["role"] == "assistant" && row["text"] == "ALPHA")
        .expect("ALPHA committed");
    let alpha_id = alpha_row["id"].as_str().unwrap().to_owned();

    // 1) Slow 1.5 s Send commit on the awake agent: concurrent tail/after/before must stay < 300 ms.
    let addr = host.address.clone();
    let tok = host.token.clone();
    let send_thread = std::thread::spawn(move || {
        timed_post(
            &addr,
            &tok,
            "/send",
            &json!({
                "session": "wal-agent",
                "text": "[gate] second turn",
                "client_msg_id": "m2",
                "trace_id": "trace-m2",
            }),
        )
    });
    std::thread::sleep(Duration::from_millis(200));

    let (tail_dt, tail_st, tail_body) = timed_get(
        &host.address,
        &host.token,
        "/log?session=wal-agent&limit=47&delivery_since=0",
    );
    let (after_dt, after_st, after_body) = timed_get(
        &host.address,
        &host.token,
        &format!("/log?session=wal-agent&after_revision={after_rev}&limit=48"),
    );
    let (before_dt, before_st, before_body) = timed_get(
        &host.address,
        &host.token,
        &format!("/log?session=wal-agent&before={alpha_id}&limit=49"),
    );

    assert_eq!(tail_st, 200, "{tail_body}");
    assert_eq!(after_st, 200, "{after_body}");
    assert_eq!(before_st, 200, "{before_body}");
    assert!(
        tail_dt.as_millis() < READ_BUDGET_MS,
        "awake /log tail blocked behind 1.5s Send commit: {} ms",
        tail_dt.as_millis()
    );
    assert!(
        after_dt.as_millis() < READ_BUDGET_MS,
        "awake /log after blocked behind 1.5s Send commit: {} ms",
        after_dt.as_millis()
    );
    assert!(
        before_dt.as_millis() < READ_BUDGET_MS,
        "awake /log before blocked behind 1.5s Send commit: {} ms",
        before_dt.as_millis()
    );
    assert!(
        tail_body["turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["text"] == "ALPHA"),
        "tail must return committed ALPHA: {tail_body}"
    );
    assert_eq!(tail_body["delivery_bootstrap"], true, "{tail_body}");
    assert!(
        after_body["turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["text"] == "ALPHA"),
        "after must return committed ALPHA: {after_body}"
    );
    assert!(
        before_body["turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "u-m1"),
        "before must return committed u-m1: {before_body}"
    );

    let (send_dt, send_st, send_body) = send_thread.join().unwrap();
    assert_eq!(send_st, 200, "{send_body}");
    assert!(
        send_dt >= Duration::from_millis(DELAY_MS - 300),
        "expected slow Send commit >= 1200 ms, got {} ms",
        send_dt.as_millis()
    );

    // 2) Slow 1.5 s SpoolChanged commit while turn 2 is live: concurrent /log reads stay < 300 ms.
    wait_long(&host, "wal-agent", "gated turn 2 to start", || {
        place.root.join("started").exists()
    });
    std::fs::write(place.root.join("release"), "").unwrap();
    std::thread::sleep(Duration::from_millis(250));

    let (spool_tail_dt, spool_tail_st, spool_tail_body) = timed_get(
        &host.address,
        &host.token,
        "/log?session=wal-agent&limit=53&delivery_since=0",
    );
    let (spool_after_dt, spool_after_st, spool_after_body) = timed_get(
        &host.address,
        &host.token,
        &format!("/log?session=wal-agent&after_revision={after_rev}&limit=54"),
    );
    let (spool_before_dt, spool_before_st, spool_before_body) = timed_get(
        &host.address,
        &host.token,
        &format!("/log?session=wal-agent&before={alpha_id}&limit=55"),
    );
    assert_eq!(spool_tail_st, 200, "{spool_tail_body}");
    assert_eq!(spool_after_st, 200, "{spool_after_body}");
    assert_eq!(spool_before_st, 200, "{spool_before_body}");
    assert!(
        spool_tail_dt.as_millis() < READ_BUDGET_MS,
        "awake /log tail blocked behind SpoolChanged commit: {} ms",
        spool_tail_dt.as_millis()
    );
    assert!(
        spool_after_dt.as_millis() < READ_BUDGET_MS,
        "awake /log after blocked behind SpoolChanged commit: {} ms",
        spool_after_dt.as_millis()
    );
    assert!(
        spool_before_dt.as_millis() < READ_BUDGET_MS,
        "awake /log before blocked behind SpoolChanged commit: {} ms",
        spool_before_dt.as_millis()
    );
    assert!(
        spool_tail_body["turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "u-m2"),
        "SpoolChanged tail must include committed u-m2: {spool_tail_body}"
    );
    wait_long(&host, "wal-agent", "second turn reply BETA", || {
        host.conversation("wal-agent")
            .iter()
            .any(|(role, text)| role == "assistant" && text == "BETA")
    });

    // 3) Slow 1.5 s fleet Keep commit (POST /agent-schedules): concurrent fleet Kept/Listed reads
    //    (/backend-usage?refresh=1 and /log) must stay < 300 ms while Keep is in flight.
    let (st1, sched1) = host.ask(
        "POST",
        "/agent-schedules",
        Some(&json!({
            "session": "wal-agent",
            "name": "s1",
            "cron_expression": "0 0 1 1 *",
            "prompt": "ping 1",
            "enabled": false,
        })),
    );
    assert!(st1 == 200 || st1 == 201, "create s1 ({st1}): {sched1}");

    let addr = host.address.clone();
    let tok = host.token.clone();
    let keep_thread = std::thread::spawn(move || {
        timed_post(
            &addr,
            &tok,
            "/agent-schedules",
            &json!({
                "session": "wal-agent",
                "name": "s2",
                "cron_expression": "0 0 2 1 *",
                "prompt": "ping 2",
                "enabled": false,
            }),
        )
    });
    std::thread::sleep(Duration::from_millis(200));

    let (usage_dt, usage_st, usage_body) =
        timed_get(&host.address, &host.token, "/backend-usage?refresh=1");
    let (log_dt, log_st, log_body) = timed_get(
        &host.address,
        &host.token,
        "/log?session=wal-agent&limit=61",
    );
    assert_eq!(usage_st, 200, "{usage_body}");
    assert_eq!(log_st, 200, "{log_body}");
    assert!(
        usage_dt.as_millis() < READ_BUDGET_MS,
        "fleet Kept/Listed (/backend-usage) blocked behind 1.5s Keep commit: {} ms",
        usage_dt.as_millis()
    );
    assert!(
        log_dt.as_millis() < READ_BUDGET_MS,
        "/log (kept_listed usage rollup) blocked behind 1.5s Keep commit: {} ms",
        log_dt.as_millis()
    );
    assert!(usage_body["backends"].is_object() || usage_body["backends"].is_array(), "{usage_body}");
    assert!(
        log_body["turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["text"] == "BETA"),
        "post-commit /log must include BETA: {log_body}"
    );

    let (keep_dt, keep_st, keep_body) = keep_thread.join().unwrap();
    assert!(keep_st == 200 || keep_st == 201, "create s2 ({keep_st}): {keep_body}");
    assert!(
        keep_dt >= Duration::from_millis(DELAY_MS - 300),
        "expected slow fleet Keep commit >= 1200 ms, got {} ms",
        keep_dt.as_millis()
    );

    let schedules = host.get("/agent-schedules");
    let list = schedules["schedules"].as_array().unwrap();
    assert!(
        list.iter().any(|s| s["name"] == "s1") && list.iter().any(|s| s["name"] == "s2"),
        "both schedules committed cleanly: {schedules}"
    );
}
