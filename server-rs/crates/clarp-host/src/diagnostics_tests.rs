use super::*;
#[tokio::test]
async fn diagnostic_writer_blockage_preserves_the_queue_bound_and_producer_progress() {
    use clarp_ports::clock::ManualClock;
    struct Blocked {
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
        receipts: mpsc::UnboundedSender<Vec<Value>>,
    }
    impl DiagnosticStore for Blocked {
        fn append(&mut self, _: i64, records: &[Row]) -> std::io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            let batch = records
                .iter()
                .map(|(_, v)| serde_json::from_slice(v).unwrap())
                .collect();
            self.receipts.send(batch).unwrap();
            Ok(0)
        }
    }
    let (entered, blocked) = tokio::sync::oneshot::channel();
    let (release, unblock) = std::sync::mpsc::channel();
    let (receipts, mut results) = mpsc::unbounded_channel();
    let store = Blocked {
        entered: Some(entered),
        release: unblock,
        receipts,
    };
    let setting = Settings::update(&json!({"enabled":true,"categories":["client"]})).unwrap();
    let capture = Capture::start(
        Box::new(store),
        Arc::new(ManualClock::starting_at(1)),
        setting,
        PathBuf::new(),
    );
    assert!(capture.emit("client", 1, || json!({"seq":0})));
    tokio::time::timeout(Duration::from_secs(3), blocked)
        .await
        .unwrap()
        .unwrap();
    for seq in 1..=256 {
        assert!(capture.emit("client", 1, || json!({"seq":seq})));
    }
    assert!(!capture.emit("client", 1, || panic!(
        "the rejected event may not allocate"
    )));
    assert_eq!(capture.dropped.load(Ordering::Relaxed), 1);
    release.send(()).unwrap();
    let mut numbers = Vec::new();
    while numbers.len() < 257 {
        let batch = tokio::time::timeout(Duration::from_secs(3), results.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!batch.is_empty() && batch.len() <= 64);
        numbers.extend(batch.iter().map(|v| v["event"]["seq"].as_u64().unwrap()));
    }
    assert_eq!(numbers, (0..257).collect::<Vec<_>>());
}

#[tokio::test]
async fn diagnostic_request_captures_only_allowed_log_query_fields() {
    use axum::{Router, body::Body, middleware, routing::get};
    use clarp_ports::clock::ManualClock;
    use tower::ServiceExt;
    // A stand-in for the file store receives exactly what the writer was given.
    struct Probe(tokio::sync::mpsc::UnboundedSender<Value>);
    impl DiagnosticStore for Probe {
        fn append(&mut self, _: i64, records: &[Row]) -> std::io::Result<usize> {
            for (_, bytes) in records {
                self.0.send(serde_json::from_slice(bytes).unwrap()).unwrap();
            }
            Ok(0)
        }
    }
    let (tx, mut records) = mpsc::unbounded_channel();
    let clock: Arc<dyn Clock + Send + Sync> = Arc::new(ManualClock::starting_at(123));
    let capture = Capture::start(
        Box::new(Probe(tx)),
        clock.clone(),
        Settings::update(&json!({"enabled":true,"categories":["database","transcript"]}))
            .unwrap(),
        PathBuf::new(),
    );
    let app = Router::new()
        .route("/agents/{id}", get(|| async { StatusCode::ACCEPTED }))
        .route(
            "/log",
            get(|| async { StatusCode::ACCEPTED }).post(|| async { StatusCode::ACCEPTED }),
        )
        .layer(middleware::from_fn_with_state(
            (capture.clone(), clock),
            request,
        ));
    for (method, uri, pattern, log_fields) in [
        (
            "GET",
            "/agents/private-path?session=private-other&secret=private-query",
            "/agents/{id}",
            None,
        ),
        (
            "POST",
            "/log?session=private-post&after_revision=99",
            "/log",
            None,
        ),
        (
            "GET",
            "/log?session=oak%2Dtwo&after_revision=00042&token=private-token&text=private-text",
            "/log",
            Some(("oak-two", "00042")),
        ),
    ] {
        let reply = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::ACCEPTED);
        let record = tokio::time::timeout(Duration::from_secs(3), records.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record["at"], 123);
        let event = &record["event"];
        assert_eq!(event["route"], pattern);
        assert_eq!(event["status"], 202);
        assert_eq!(event["method"], method);
        assert!(event["duration_ms"].is_number());
        assert!(!record.to_string().contains("private-"));
        if let Some((session, revision)) = log_fields {
            assert_eq!(event["session"], session);
            assert_eq!(event["after_revision"], revision);
            assert_eq!(event.as_object().unwrap().len(), 6);
        } else {
            assert_eq!(event.as_object().unwrap().len(), 4);
        }
    }
    capture.transcription(3000, Some("transcription failed"), 99, Some(Instant::now()));
    let record = tokio::time::timeout(Duration::from_secs(3), records.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record["event"]["size"], 99);
    assert_eq!(record["event"]["ok"], false);
    capture.transcription(4000, None, 0, None);
    assert_eq!(
        capture.subsystems()["stt"],
        json!({"last_success_at":4.0,"last_error_at":3.0,"last_error":"transcription failed"})
    );
}
#[test]
fn diagnostic_producers_record_metadata_under_their_own_categories() {
    let (queue, mut read) = mpsc::channel(8);
    let desk = Capture {
        bits: AtomicU16::new(0),
        queue,
        dropped: Default::default(),
        settings_lock: Default::default(),
        resources: watch::channel(false).0,
        health: Default::default(),
    };
    for selected in ["agents", "network", "voice", "database"] {
        desk.bits.store(
            Settings::update(&json!({"enabled":true,"categories":[selected]}))
                .unwrap()
                .0,
            Ordering::Release,
        );
        for kind in ["accepted", "started", "settled"] {
            desk.turn(1, kind, "fixture-id", 7);
        }
        desk.relay_connected(2, 8);
        desk.relay_lost(3, true, (11, 12));
        desk.synthesis(4, false, 17, Some(Instant::now()));
        assert_eq!(
            desk.subsystems()["tts_worker"]["last_error"],
            "speech failed"
        );
        let mut events = Vec::new();
        while let Ok((_, bytes)) = read.try_recv() {
            let record: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(record["category"], selected);
            events.push(record["event"].clone());
        }
        match selected {
            "agents" => assert_eq!(
                events,
                ["accepted", "started", "settled"]
                    .map(|kind| json!({"kind":kind,"agent_id":"fixture-id","turn":7}))
            ),
            "network" => assert_eq!(
                events,
                [
                    json!({"kind":"relay_connected","session":8}),
                    json!({"kind":"relay_lost","connected":true,"http_count":11,"socket_count":12})
                ]
            ),
            "voice" => {
                assert_eq!(events.len(), 1);
                assert!(events[0]["duration_ms"].is_number());
                assert_eq!(events[0]["bytes"], 17);
                assert_eq!(events[0]["ok"], false);
            }
            _ => assert!(events.is_empty()),
        }
    }
}
#[test]
fn diagnostic_resource_sample_uses_only_the_named_measurements() {
    let root = std::env::temp_dir().join(format!("clarp-diag-sample-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let procfs = root.join("proc");
    let data = root.join("data");
    for p in [procfs.join("self"), procfs.join("pressure"), data.clone()] {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(
        procfs.join("self/status"),
        "Name: private-process\nVmHWM: 123 kB\nThreads: 7\n",
    )
    .unwrap();
    std::fs::write(procfs.join("loadavg"), "0.25 0.3 0.5 1/100 999\n").unwrap();
    for kind in ["cpu", "io", "memory"] {
        std::fs::write(
            procfs.join("pressure").join(kind),
            "some avg10=1.0 avg60=2.0 total=999\n",
        )
        .unwrap();
    }
    std::fs::write(data.join("fleet.db"), b"synthetic").unwrap();
    let v = sample_from(&data, &procfs);
    assert_eq!(v["process_rss_kb"], 123);
    assert_eq!(v["process_threads"], 7);
    assert_eq!(v["load_1m"], 0.25);
    assert_eq!(v["state_bytes"], 9);
    assert_eq!(v["telemetry_bytes"], 0);
    for kind in ["cpu", "io", "memory"] {
        assert_eq!(v[format!("{kind}_avg10")], 1.0);
        assert_eq!(v[format!("{kind}_avg60")], 2.0);
    }
    assert_eq!(v.as_object().unwrap().len(), 12);
    std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn diagnostic_client_limit_includes_the_envelope_and_preserves_identifiers() {
    let (queue, mut read) = mpsc::channel(1);
    let capture = Capture {
        bits: AtomicU16::new(
            Settings::update(&json!({"enabled":true,"categories":["client"]}))
                .unwrap()
                .0,
        ),
        queue,
        dropped: Default::default(),
        settings_lock: Default::default(),
        resources: watch::channel(false).0,
        health: Default::default(),
    };
    let at = 99;
    let category = "client";
    let make = |n| {
        rules::client_event(
            &json!({"event":"micFail","session":"fixture","detail":"a".repeat(n)}),
            "micFail",
        )
    };
    let overhead = compact_bytes(&json!({"at":at,"category":category,"event":make(1)})) - 1;
    for limit in [MAX_RECORD - 1, MAX_RECORD, MAX_RECORD + 1] {
        let event = make(limit - overhead);
        let expected = compact_bytes(&event["detail"]);
        assert!(capture.emit(category, at, || event));
        let (_, data) = read.try_recv().unwrap();
        let record: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(record["event"]["session"], "fixture");
        assert_eq!(record["event"]["name"], "micFail");
        if limit <= MAX_RECORD {
            assert_eq!(data.len(), limit);
            assert!(record["event"]["detail"]["msg"].is_string());
        } else {
            assert_eq!(
                record["event"]["detail"],
                json!({"_truncated":{"original_bytes":expected,"limit_bytes":MAX_RECORD}})
            );
            assert!(data.len() < limit);
        }
    }
}
#[test]
fn diagnostic_queue_drops_new_events_without_building_them() {
    let (queue, mut read) = mpsc::channel(1);
    let capture = Capture {
        bits: AtomicU16::new(0),
        queue,
        dropped: Default::default(),
        settings_lock: Default::default(),
        resources: watch::channel(false).0,
        health: Default::default(),
    };
    assert!(!capture.emit("agents", 0, || panic!("allocated while disabled")));
    capture.bits.store(
        Settings::update(&json!({"enabled":true,"categories":["agents"]}))
            .unwrap()
            .0,
        Ordering::Release,
    );
    assert!(capture.emit("agents", 0, || json!({"kind":"first"})));
    for _ in 0..128 {
        assert!(!capture.emit("agents", 1, || panic!("allocated while full")));
    }
    assert_eq!(capture.dropped.load(Ordering::Relaxed), 128);
    let (_, first) = read.try_recv().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&first).unwrap()["event"]["kind"],
        "first"
    );
    assert!(!capture.emit("agents", 2, || Value::String("x".repeat(MAX_RECORD))));
    assert!(read.try_recv().is_err());
}
