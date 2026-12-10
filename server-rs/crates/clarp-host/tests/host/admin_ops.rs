use super::*;

/// Forwards two `/tools/run` calls to the real Host, dropping the TCP response on the first
/// call after the Host completes it, and verifying the retry carries the exact same `call_id`.
fn drop_first_tool_reply(host: &Host) -> (String, std::thread::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (upstream, token) = (host.address.clone(), host.token.clone());
    let worker = std::thread::spawn(move || {
        let mut first_id = String::new();
        let mut first_reply = Value::Null;
        for first in [true, false] {
            let mut connection = None;
            wait_for("the tool to connect", || {
                connection = listener.accept().ok().map(|(socket, _)| socket);
                connection.is_some()
            });
            let mut connection = connection.unwrap();
            connection.set_nonblocking(false).unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = whole_request(&mut connection);
            let (head, body) = request.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("POST /tools/run "), "{head}");
            let body: Value = serde_json::from_str(body).unwrap();
            let call_id = body["call_id"]
                .as_str()
                .expect("write tool must send call_id")
                .to_string();
            let (status, reply) =
                clarp_host::admin::post(&upstream, "/tools/run", &token, &body).unwrap();
            assert_eq!((status, &reply["exit"]), (200, &json!(0)), "{reply}");
            if first {
                first_id = call_id;
                first_reply = reply;
                // Close without replying so the client retries with the same `call_id`.
                continue;
            }
            assert_eq!(call_id, first_id, "retry must reuse the same call_id");
            assert_eq!(reply, first_reply, "Host must replay identical ToolAnswer");
            let reply_text = reply.to_string();
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_text}",
                reply_text.len()
            )
            .unwrap();
        }
        (first_id, first_reply)
    });
    (address, worker)
}

#[test]
fn admin_prompt_retries_idempotently_across_lost_reply_and_warns_when_unanswered() {
    let place = Place::new("admin-write-idempotency");
    let host = place.start();
    let session = host.new_agent("Ada");

    // 1. Direct duplicate POSTs to /tools/run with the same `call_id` execute once.
    let direct_body = json!({
        "tool": "clarp-admin",
        "argv": ["prompt", "--to", &session, "--origin", "automation", "--text", "once-only-body"],
        "cwd": place.root.display().to_string(),
        "env": {},
        "call_id": "call-direct-dedup-1",
    });
    let r1 = host.post("/tools/run", direct_body.clone());
    let r2 = host.post("/tools/run", direct_body);
    assert_eq!(r1["exit"], json!(0), "{r1}");
    assert_eq!(r2, r1);
    wait_for("first prompt turn settles", || {
        host.turns(&session)
            .iter()
            .filter(|row| {
                row["role"] == "user"
                    && row["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("once-only-body"))
            })
            .count()
            == 1
    });

    // 2. Real CLI retry when the first HTTP reply is dropped delivers the prompt once.
    let (proxy_addr, proxy) = drop_first_tool_reply(&host);
    let retried = place
        .host_command()
        .args([
            "tool",
            "clarp-admin",
            "prompt",
            "--to",
            &session,
            "--origin",
            "automation",
            "--text",
            "retried-once-body",
        ])
        .current_dir(&place.root)
        .env("CLARP_HOST_ADDR", &proxy_addr)
        .env("CLARP_HOST_TOKEN", &host.token)
        .env("CLARP_TEST_TOOL_RETRY_DELAY_MS", "20")
        .ended();
    assert!(
        retried.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&retried.stderr)
    );
    let (call_id, _reply) = proxy.join().unwrap();
    assert!(call_id.starts_with("call-"), "{call_id}");
    wait_for("retried prompt appears in log", || {
        host.turns(&session).iter().any(|row| {
            row["role"] == "user"
                && row["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("retried-once-body"))
        })
    });
    let turns = host.turns(&session);
    let count_once = turns
        .iter()
        .filter(|row| {
            row["role"] == "user"
                && row["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("once-only-body"))
        })
        .count();
    let count_retried = turns
        .iter()
        .filter(|row| {
            row["role"] == "user"
                && row["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("retried-once-body"))
        })
        .count();
    assert_eq!(count_once, 1, "direct duplicate call must deliver once");
    assert_eq!(count_retried, 1, "retried CLI prompt must deliver once");

    // 3. When retries are exhausted on an unanswered write, stderr warns and shows how to read back.
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = closed_listener.local_addr().unwrap().to_string();
    drop(closed_listener);
    let unanswered = place
        .host_command()
        .args([
            "tool",
            "clarp-admin",
            "prompt",
            "--to",
            &session,
            "--origin",
            "automation",
            "--text",
            "maybe landed",
        ])
        .current_dir(&place.root)
        .env("CLARP_HOST_ADDR", &dead_addr)
        .env("CLARP_HOST_TOKEN", &host.token)
        .env("CLARP_TEST_TOOL_RETRY_DELAY_MS", "10")
        .ended();
    assert_eq!(unanswered.status.code(), Some(69));
    let stderr = String::from_utf8_lossy(&unanswered.stderr);
    assert!(stderr.contains("does not answer"), "{stderr}");
    assert!(stderr.contains("may yet land"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "pod-admin search \"maybe landed\" --session {session}"
        )),
        "{stderr}"
    );
}

#[test]
fn admin_doctor_backup_skills_and_release_guidance_work_end_to_end() {
    let place = Place::new("admin-ops-911");
    let owner = "admin-ops-owner-token";
    let host = place.start_with(owner, &[]);
    let _session = host.new_agent("Ada");
    let run = |args: &[&str]| tool(&host, &place.root, None, args);

    // 1. `clarp-admin doctor` (human and JSON)
    let (exit, stdout, stderr) = run(&["clarp-admin", "doctor"]);
    assert_eq!(exit, 0, "{stderr}");
    assert!(stdout.contains("OK    Host:"), "{stdout}");
    assert!(stdout.contains("OK    Data:"), "{stdout}");
    assert!(stdout.contains("OK    Agents:"), "{stdout}");

    let (exit, stdout, stderr) = run(&["clarp-admin", "doctor", "--json"]);
    assert_eq!(exit, 0, "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["contract"], clarp_host::edge::HOST_CONTRACT);
    assert!(report["agents"]["total"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(report["agents"]["broken"], json!([]));
    assert!(report["open_files"]["open"].as_u64().unwrap_or(0) > 0);

    // 2. `clarp-admin backup create` requires owner token
    let backup_dir = place.root.join("backup-out");
    let tools_token = clarp_host::tool_token(owner);
    let refused = place
        .host_command()
        .args([
            "tool",
            "clarp-admin",
            "backup",
            "create",
            backup_dir.to_str().unwrap(),
        ])
        .current_dir(&place.root)
        .env("CLARP_HOST_ADDR", &host.address)
        .env("CLARP_TOOL_TOKEN", &tools_token)
        .env_remove("CLARP_HOST_TOKEN")
        .ended();
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("administrator token"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // 3. `clarp-admin backup create` and `verify` succeed, and detect tampering
    let (exit, stdout, stderr) = run(&[
        "clarp-admin",
        "backup",
        "create",
        backup_dir.to_str().unwrap(),
    ]);
    assert_eq!(exit, 0, "{stderr}");
    let created: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(created["ok"], true, "{created}");
    assert!(created["databases"].as_u64().unwrap_or(0) >= 2, "{created}");

    let (exit, stdout, stderr) = run(&[
        "clarp-admin",
        "backup",
        "verify",
        backup_dir.to_str().unwrap(),
    ]);
    assert_eq!(exit, 0, "{stderr}");
    let verified: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(verified["ok"], true, "{verified}");
    assert!(
        verified["verified"].as_u64().unwrap_or(0) >= 2,
        "{verified}"
    );

    // Tamper with backed-up fleet.db -> verify reports failure
    let fleet_copy = backup_dir.join("fleet.db");
    let mut bytes = std::fs::read(&fleet_copy).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&fleet_copy, bytes).unwrap();
    let (exit, stdout, _stderr) = run(&[
        "clarp-admin",
        "backup",
        "verify",
        backup_dir.to_str().unwrap(),
    ]);
    assert_eq!(exit, 1, "{stdout}");
    let bad: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(bad["ok"], false, "{bad}");

    // 4. `backup restore`, `skills repair-links`, `update`, `rollback` (both `pod-admin` and `clarp-admin`)
    let (exit, _stdout, stderr) = run(&[
        "pod-admin",
        "backup",
        "restore",
        backup_dir.to_str().unwrap(),
    ]);
    assert_eq!(exit, 1, "{stderr}");
    assert!(
        stderr.contains("pod-admin backup restore:"),
        "expected offline restore verification refusal: {stderr}"
    );

    for admin in ["pod-admin", "clarp-admin"] {
        let (exit, stdout, stderr) = run(&[admin, "skills", "repair-links"]);
        assert_eq!(exit, 0, "{admin}: {stderr}");
        let repaired: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(repaired["ok"], true, "{admin}: {repaired}");

        let (exit, _stdout, stderr) = run(&[admin, "update"]);
        assert_eq!(exit, 69, "{admin}: {stderr}");
        assert!(stderr.contains("install-host"), "{admin}: {stderr}");
        assert!(
            !stderr.contains("not available on this Host yet"),
            "{admin}: {stderr}"
        );

        let (exit, _stdout, stderr) = run(&[admin, "rollback"]);
        assert_eq!(exit, 69, "{admin}: {stderr}");
        assert!(stderr.contains("install-host --rollback"), "{admin}: {stderr}");
        assert!(
            !stderr.contains("not available on this Host yet"),
            "{admin}: {stderr}"
        );
    }
}
