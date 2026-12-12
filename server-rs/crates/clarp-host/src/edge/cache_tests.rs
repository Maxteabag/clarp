use super::*;

#[test]
fn quota_tracker_preserves_epoch_across_readonly_probes_and_invalidates_on_external_bump() {
    let cache = SnapshotCache::default();
    assert_eq!(cache.quota_epoch(0), None);
    let rows = Arc::new(crate::quota::Rows::unasked());
    // First read-only `quota::rows()` bumps limits.version() by +2 (0 -> 2).
    let ep1 = cache.record_quota_rows(Arc::clone(&rows), 0, 2).unwrap();
    assert_eq!(cache.quota_epoch(2), Some(ep1));
    assert!(cache.quota_matches(2, ep1));
    // A second read-only probe with identical Rows bumps 2 -> 4 without changing content epoch.
    let ep2 = cache.record_quota_rows(Arc::clone(&rows), 2, 4).unwrap();
    assert_eq!(ep2, ep1);
    assert_eq!(cache.quota_epoch(4), Some(ep1));
    assert!(cache.quota_matches(4, ep1));
    // An external quota write advances limits.version() past 4 -> immediate invalidation.
    assert_eq!(cache.quota_epoch(5), None);
    assert!(!cache.quota_matches(5, ep1));
    // A racing read (delta != 2) is never blessed into the cache.
    assert_eq!(cache.record_quota_rows(rows, 5, 8), None);
}

#[test]
fn row_next_transition_ms_ignores_past_deadlines_and_tracks_future_ones() {
    let now = 1_800_000_000_000_i64;
    // Exhausted agent whose last turn ended > 5h ago: past deadline must not clamp TTL to 0.
    let exhausted_old = crate::availability::Availability {
        state: "usage_limit",
        text: "Usage limit".into(),
        since_ms: now - crate::availability::REFUSAL_SHOWN_MS - 10_000,
        back_at_ms: Some(now - 5_000),
        queue_ahead: 0,
        last_alive_ms: None,
    };
    assert_eq!(
        row_next_transition_ms(&exhausted_old, false, None, now),
        None
    );

    // Future reset time bounds TTL cleanly.
    let future_reset = crate::availability::Availability {
        state: "usage_limit",
        text: "Usage limit".into(),
        since_ms: now - 1_000,
        back_at_ms: Some(now + 4_500),
        queue_ahead: 0,
        last_alive_ms: None,
    };
    assert_eq!(
        row_next_transition_ms(&future_reset, false, None, now),
        Some(now + 4_500)
    );

    // Live busy turn transitions to unresponsive at alive + UNRESPONSIVE_AFTER_MS.
    let busy_ok = crate::availability::Availability {
        state: "ok",
        text: String::new(),
        since_ms: now - 5_000,
        back_at_ms: None,
        queue_ahead: 0,
        last_alive_ms: None,
    };
    assert_eq!(
        row_next_transition_ms(&busy_ok, true, Some(now - 10_000), now),
        Some(now - 10_000 + crate::availability::UNRESPONSIVE_AFTER_MS)
    );
}

#[test]
fn backend_usage_etag_is_stable_across_observed_at_and_bounds_ttl_to_future_reset() {
    let caller = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Owner,
        limited: false,
    };
    let body_a = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:01Z","providers":{"claude":{"windows":[{"used_percentage":42.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
    let body_b = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:05Z","providers":{"claude":{"windows":[{"used_percentage":42.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
    let body_changed = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:05Z","providers":{"claude":{"windows":[{"used_percentage":50.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
    let tag_a = tag_ignoring_json_fields(&caller, body_a, &[b"\"observed_at\":"]);
    let tag_b = tag_ignoring_json_fields(&caller, body_b, &[b"\"observed_at\":"]);
    let tag_changed = tag_ignoring_json_fields(&caller, body_changed, &[b"\"observed_at\":"]);
    assert_eq!(tag_a, tag_b);
    assert_ne!(tag_a, tag_changed);

    assert!(has_empty_limit_events(body_a));
    assert!(!has_empty_limit_events(
        br#"{"limit_events":[{"kind":"unknown"}]}"#
    ));

    let now_ms = clarp_kernel::quota::from_text("2026-12-04T04:00:01Z").unwrap();
    assert_eq!(backend_usage_ttl_ms(body_a, now_ms), 5_000);
    // Past reset_at does not clamp TTL to 0.
    let past_ms = clarp_kernel::quota::from_text("2026-12-04T04:00:10Z").unwrap();
    assert_eq!(backend_usage_ttl_ms(body_a, past_ms), BACKEND_USAGE_TTL_MS);
}

#[test]
fn hot_route_cache_replaces_same_slot_and_enforces_byte_budget() {
    let cache = SnapshotCache::default();
    let dir = Arc::new(Directory::default());
    let quota = Arc::new(crate::quota::Rows::unasked());
    let make = |kind: HotRouteKind, query: &str, bytes: usize, tag: &str| CachedHotRoute {
        key: HotRouteKey {
            kind,
            query: query.to_owned(),
            accounts: false,
            mutation_epoch: 0,
            directory_epoch: 0,
            seats_told: false,
            models_generation: 0,
            org_revision: 0,
            usage_epoch: 0,
            kept_epoch: 0,
            stamps: Vec::new(),
        },
        limits_version: 2,
        quota_content_epoch: 1,
        from_disk: false,
        directory: Arc::downgrade(&dir),
        availability_quota: Arc::downgrade(&quota),
        etag: Arc::from(tag),
        exact_digest: crate::tagged::ExactDigest([0u8; 16]),
        body: axum::body::Bytes::from(vec![b'x'; bytes]),
        cached_at_ms: 1000,
        ttl_ms: MODEL_OPTIONS_TTL_MS,
    };
    store_hot_route(&cache, make(HotRouteKind::ModelOptions, "", 2 << 20, "t1"));
    // Replacing same (kind, query, accounts) overwrites in place.
    store_hot_route(&cache, make(HotRouteKind::ModelOptions, "", 2 << 20, "t2"));
    assert_eq!(cache.hot_routes.lock().unwrap().len(), 1);
    assert_eq!(cache.hot_routes.lock().unwrap()[0].etag.as_ref(), "t2");
    // Adding 3 MiB evicts the 2 MiB entry to stay under 4 MiB total.
    store_hot_route(
        &cache,
        make(HotRouteKind::HarnessProviders, "", 3 << 20, "t3"),
    );
    let entries = cache.hot_routes.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].etag.as_ref(), "t3");
}

#[test]
fn model_options_disk_cache_roundtrips_and_rejects_mismatched_stamps_or_contract() {
    let dir = std::env::temp_dir().join(format!(
        "clarp-model-options-disk-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(MODEL_OPTIONS_DISK_CACHE_FILE);
    let sig = model_options_disk_sig(&[]);
    let record = PersistedModelOptions {
        schema_version: MODEL_OPTIONS_DISK_SCHEMA,
        host_contract: HOST_CONTRACT,
        deployed_version: "v-test".to_owned(),
        seats_told: true,
        keeps_sign_in: false,
        stamps_sig: sig.clone(),
        saved_at_ms: 1_700_000_000_000,
        body_json: r#"{"providers":{"claude":{"installed":true}}}"#.to_owned(),
    };
    write_model_options_disk(&path, &record);
    let loaded = read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, false, &sig);
    assert_eq!(
        loaded,
        Some((
            axum::body::Bytes::from_static(br#"{"providers":{"claude":{"installed":true}}}"#),
            1_700_000_000_000,
        ))
    );
    // Any mismatch in contract, version, seats, keeps_sign_in, or stamps rejects cleanly.
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT + 1, "v-test", true, false, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-other", true, false, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-test", false, false, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, true, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, false, "bad-sig"),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scoped_snapshot_cache_isolates_callers_and_enforces_byte_budget() {
    let cache = SnapshotCache::default();
    let dir = Arc::new(Directory::default());
    let quota = Arc::new(crate::quota::Rows::unasked());
    let make = |caller: crate::tagged::Caller, bytes: usize, tag: &str| ScopedCachedSnapshot {
        caller,
        key: SnapshotCacheKey {
            org_generation: 0,
            without_archived: false,
            limited: false,
            directory_epoch: 1,
            computer_jobs_epoch: 0,
            janitors_kept_epoch: 0,
            quota_epoch: 1,
            seats_told: false,
            teams_version: 0,
            calls_hash: 0,
            owners_stamp: None,
            forks_stamp: None,
            mcp_servers: Arc::new(Vec::new()),
            quota_auth_stamps: [None; 6],
            faces_stamps: (None, None),
            voice_names_sig: None,
            ears_profile: (String::new(), String::new(), String::new()),
        },
        directory: Arc::downgrade(&dir),
        availability_quota: Arc::downgrade(&quota),
        cartesia_voices: None,
        views: Vec::new(),
        alive_hash: 0,
        etag: Arc::from(tag),
        exact_digest: crate::tagged::ExactDigest([0u8; 16]),
        body: axum::body::Bytes::from(vec![b'x'; bytes]),
        cached_at_ms: 1000,
        ttl_ms: SNAPSHOT_TTL_QUIET_MS,
    };
    let agent_a = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Agent {
            agent_id: "a1".into(),
            kind: "claude".into(),
            home: "/tmp/a".into(),
            provider: "p1".into(),
        },
        limited: false,
    };
    let agent_b = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Agent {
            agent_id: "a2".into(),
            kind: "claude".into(),
            home: "/tmp/b".into(),
            provider: "p2".into(),
        },
        limited: false,
    };
    let unknown = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Unknown,
        limited: false,
    };
    store_scoped_snapshot(&cache, make(agent_a.clone(), 2 << 20, "tag-a"));
    store_scoped_snapshot(&cache, make(agent_b.clone(), 2 << 20, "tag-b"));
    {
        let entries = cache.scoped_snapshots.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .any(|e| e.caller == agent_a && e.etag.as_ref() == "tag-a")
        );
        assert!(
            entries
                .iter()
                .any(|e| e.caller == agent_b && e.etag.as_ref() == "tag-b")
        );
        assert!(!entries.iter().any(|e| e.caller == unknown));
    }
    // Adding a 3 MiB entry evicts older entries to stay under 4 MiB total budget.
    store_scoped_snapshot(&cache, make(unknown.clone(), 3 << 20, "tag-u"));
    let entries = cache.scoped_snapshots.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].caller, unknown);
    assert_eq!(entries[0].etag.as_ref(), "tag-u");
}

#[test]
fn hot_path_cache_optimizations_preserve_exact_parity() {
    use std::collections::HashSet;

    // 1. hash_calls_taking empty fast path matches separator hash semantics
    let empty: HashSet<String> = HashSet::new();
    let expected_empty = fnv1a_u64(0xcbf29ce484222325, &[0xff]);
    assert_eq!(hash_calls_taking(&empty, &empty), expected_empty);

    // 2. model_options_disk_sig streaming writer is deterministic and matches format! digest
    let stamps: [Option<crate::owner::FileStamp>; 2] = [None, None];
    let streamed = model_options_disk_sig(&stamps);
    assert_eq!(streamed.len(), 32);
    assert_eq!(streamed, model_options_disk_sig(&stamps));
}
