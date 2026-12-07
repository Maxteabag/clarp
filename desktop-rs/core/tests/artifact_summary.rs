use clarp_core::artifact_summary::{self as summary, Check, Entry, HydrationCache};
use serde_json::{Value, json};

fn info(value: Value) -> clarp_core::json::Object {
    value.as_object().cloned().unwrap()
}

#[test]
fn the_feature_is_read_from_its_flag_and_introduction_never_the_contract_number() {
    let advertised = |features: Value, contract: Value| {
        summary::advertised(&info(json!({"capabilities": {"features": features}, "contract": contract})))
    };
    // The Host gives each feature the contract it landed in, not 1.
    let landed = json!({"host": 999, "features": {"artifact_summary_v1": 990}});
    assert!(advertised(json!(["artifact_summary_v1"]), landed.clone()));
    assert!(advertised(json!(["artifact_summary_v1"]), json!({"features": {"artifact_summary_v1": 1}})));
    assert!(!advertised(json!([]), landed), "listed is required");
    assert!(!advertised(json!(["artifact_summary_v1"]), json!({"host": 999})), "the introduction is required");
    for bad in [json!(0), json!(-1), json!("990"), json!(990.5), json!(true), Value::Null] {
        assert!(!advertised(json!(["artifact_summary_v1"]), json!({"features": {"artifact_summary_v1": bad.clone()}})), "{bad}");
    }
    assert!(!advertised(json!([]), json!({"host": 999, "features": {}})), "a contract number alone is not enough");
}

#[test]
fn only_the_exact_refusal_falls_back() {
    assert!(summary::is_unsupported_representation(400, "unsupported artifact representation"));
    assert!(!summary::is_unsupported_representation(400, "invalid attention query"));
    assert!(!summary::is_unsupported_representation(500, "unsupported artifact representation"));
    assert!(!summary::is_unsupported_representation(400, "Bad Request"));
    assert_eq!(summary::with_representation("/artifacts?limit=50", "summary-v1"), "/artifacts?limit=50&representation=summary-v1");
    assert_eq!(summary::with_representation("/pinned-artifacts", "summary-v1"), "/pinned-artifacts?representation=summary-v1");
    assert_eq!(summary::with_representation("/artifacts?limit=50&representation=flat-v1&order=updated", "summary-v1"), "/artifacts?limit=50&order=updated&representation=summary-v1", "instead of flat-v1, not beside it");
}

#[test]
fn markers_are_read_and_an_omitted_body_is_not_complete() {
    const HI: &str = "9c655e84ab91015eed7670dfbb369ffdc31f6efe04ef8bad2615cab6b9e63ca6";
    let row = json!({"artifact_id": "f", "type": "html_form", "updated_at": 5,
                     "content_omitted": {"reason": "summary", "bytes": 9, "sha256": format!("c1:{}", HI.to_uppercase()), "version": 2, "updated_at": 5}});
    let marker = summary::content_marker(&row).unwrap();
    assert_eq!((marker.bytes, marker.sha256.as_deref(), marker.version, marker.updated_at), (Some(9), Some(HI), json!(2), 5));
    // A hash of another kind (or none) cannot be checked: as pending.
    for other in [json!(format!("c2:{HI}")), json!(HI), json!("c1:not-hex"), json!(null)] {
        let row = json!({"content_omitted": {"reason": "summary", "sha256": other, "updated_at": 5}});
        assert_eq!(summary::content_marker(&row).unwrap().sha256, None, "{other}");
    }
    assert!(!summary::complete(&row));
    let pending = json!({"content_omitted": {"reason": "summary", "bytes": null, "size_unknown": true, "sha256": null, "hash_pending": true, "version": null, "updated_at": 9}});
    let marker = summary::content_marker(&pending).unwrap();
    assert_eq!((marker.bytes, marker.sha256, marker.version), (None, None, Value::Null));
    let mut filled = row.clone();
    summary::set_content(&mut filled, Some(String::new()));
    assert!(summary::complete(&filled), "put back, even empty");
    assert!(summary::complete(&json!({"type": "html_form", "content": ""})), "a full row");
    assert!(summary::content_marker(&json!({"content_omitted": {"reason": "other"}})).is_none());

    let digested = json!({"plan": {"goal": {"history_omitted": {"reason": "summary", "count": 3, "last_at": 7, "digest": "h1:ABCdef"}}}});
    assert_eq!(summary::history_marker(&digested).unwrap().digest.as_deref(), Some("h1:ABCdef"), "opaque: kept as sent");
    let plan = json!({"plan": {"goal": {"history_omitted": {"reason": "summary", "count": 3, "last_at": 7, "digest": null, "digest_pending": true}}}});
    let marker = summary::history_marker(&plan).unwrap();
    assert_eq!((marker.count, marker.last_at, marker.digest), (3, Some(7), None));
    assert!(!summary::complete(&plan));
    let mut plan = plan;
    summary::set_goal_history(&mut plan, Some(json!([{"at": 7}])));
    assert!(summary::complete(&plan));
    summary::set_goal_history(&mut plan, None);
    assert!(summary::goal_history(&plan).is_none());
}

#[test]
fn slim_plan_markers_and_full_plan_hydration_preserve_invariants() {
    // Broken plan without plan object or slim markers is NOT treated as an omitted slim plan.
    let broken = json!({"artifact_id": "p-broken", "type": "plan", "plan": null, "updated_at": 10});
    assert!(summary::plan_marker(&broken).is_none());
    assert!(summary::complete(&broken));

    // Full plan with `has_plan: true` and an inline plan object is already complete.
    let full_with_flag = json!({"artifact_id": "p-full", "type": "plan", "has_plan": true, "updated_at": 10, "plan": {"plan_id": "p", "items": []}});
    assert!(summary::plan_marker(&full_with_flag).is_none());
    assert!(summary::complete(&full_with_flag));

    // Stripped slim plan with `has_plan: true` and `plan: null` is incomplete until hydrated.
    let mut stripped = json!({"artifact_id": "p-slim", "type": "plan", "has_plan": true, "plan": null, "updated_at": 42});
    let marker = summary::plan_marker(&stripped).expect("slim plan marker");
    assert_eq!(marker.updated_at, 42);
    assert!(!summary::complete(&stripped));
    let from_content = json!({"artifact_id": "p-slim", "type": "plan", "content": {"plan": {"plan_id": "p-slim", "items": [{"title": "Step 1", "detail": "Full detail"}]}}});
    let extracted = summary::extract_hydrated_plan(&from_content).expect("extracts content.plan");
    summary::set_plan(&mut stripped, Some(extracted));
    assert!(summary::complete(&stripped));
    assert_eq!(stripped["plan"]["items"][0]["detail"], json!("Full detail"));

    // Wave 4 slimmed goal plan: `apply_hydrated_plan` restores stripped step details and criteria
    // while keeping `history_omitted` intact for cache reconciliation.
    let mut wave4 = json!({
        "artifact_id": "p-w4",
        "type": "plan",
        "updated_at": 100,
        "plan": {
            "plan_id": "p-w4",
            "revision": 3,
            "items": [{"title": "Clipped…", "detail": "", "status": "in_progress"}],
            "goal": {
                "outcome": "Clipped outcome…",
                "limits": "",
                "criteria": [],
                "history_omitted": {"reason": "summary", "count": 2, "last_at": 99, "digest": "h1:abc"}
            }
        }
    });
    assert!(!summary::complete(&wave4));
    let full_plan = json!({
        "plan_id": "p-w4",
        "revision": 3,
        "items": [{"title": "Full step title", "detail": "Full step detail", "status": "in_progress"}],
        "goal": {
            "outcome": "Full goal outcome",
            "limits": "Zero regressions",
            "criteria": [{"id": "c1", "text": "Green CI", "evidence": "passed"}],
            "history": [{"at": 90, "kind": "created"}, {"at": 99, "kind": "checked"}]
        }
    });
    summary::apply_hydrated_plan(&mut wave4, &full_plan);
    assert!(summary::complete(&wave4));
    assert_eq!(wave4["plan"]["items"][0]["detail"], json!("Full step detail"));
    assert_eq!(wave4["plan"]["items"][0]["title"], json!("Full step title"));
    assert_eq!(wave4["plan"]["goal"]["limits"], json!("Zero regressions"));
    assert_eq!(wave4["plan"]["goal"]["criteria"][0]["evidence"], json!("passed"));
    assert!(summary::history_marker(&wave4).is_some(), "marker preserved after hydration");
}

/// Revision 5's vectors: the decoded string, its UTF-8 bytes, its hash.
#[test]
fn the_contract_hash_vectors_hold() {
    let vectors = [
        (r#""""#, 0, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
        (r#""<p>Hi</p>""#, 9, "9c655e84ab91015eed7670dfbb369ffdc31f6efe04ef8bad2615cab6b9e63ca6"),
        (r#""\u00e9\u6f22\ud83d\ude00""#, 9, "3ea0588400cb4af7b15d0edd7dc2fe1e359a94ab6822abe8c535f4281f330a20"),
        (r#""line1\nline2\t\"q\" \\ /""#, 19, "689426335045576c85a1ac7696a1146993c503c57b489f7b2fb2e581bac1ca1b"),
        (r#""<img src=\"data:image/png;base64,iVBORw0KGgo=\">""#, 46, "9af61be3754e69b51d792026d0f7364a2bef6f29389257192c59f443e6a643d8"),
    ];
    for (wire, bytes, hex) in vectors {
        let content: String = serde_json::from_str(wire).unwrap();
        assert_eq!(content.len(), bytes, "{wire}");
        assert_eq!(summary::content_hash_of(&content), format!("c1:{hex}"), "{wire}");
        let row = json!({"content_omitted": {"reason": "summary", "sha256": format!("c1:{hex}"), "updated_at": 1}});
        let marker = summary::content_marker(&row).unwrap();
        assert_eq!(summary::check_content(marker.sha256.as_deref(), &content), Check::Match, "{wire}");
    }
    let emoji: String = serde_json::from_str(r#""é漢😀""#).unwrap();
    assert_eq!(summary::sha256_hex(&emoji), "3ea0588400cb4af7b15d0edd7dc2fe1e359a94ab6822abe8c535f4281f330a20", "raw or escaped, the same codepoints");
}

#[test]
fn content_is_checked_against_its_utf8_hash() {
    let text = "Bergen – Ålesund";
    let sha = summary::sha256_hex(text);
    assert_eq!(sha.len(), 64);
    assert_eq!(summary::check_content(Some(&sha), text), Check::Match);
    assert_eq!(summary::check_content(Some(&sha), "Bergen - Alesund"), Check::Mismatch);
    assert_eq!(summary::check_content(None, text), Check::Unknown);
    let mut entry = Entry::content("f", text, None);
    assert!(entry.has_sha256(&sha));
    assert!(!entry.has_sha256("00"));
}

#[test]
fn keys_and_scopes_tell_hosts_credentials_and_versions_apart() {
    let a = summary::scope("host-1", "https://h", "token-a");
    assert_ne!(a, summary::scope("host-1", "https://h", "token-b"), "another credential");
    assert_ne!(a, summary::scope("host-2", "https://h", "token-a"), "another Host");
    assert!(!a.contains("token-a"), "the token is not kept as such");
    assert_ne!(summary::content_key(&a, "f", 5, &json!(2)), summary::content_key(&a, "f", 6, &json!(2)));
    assert_ne!(summary::content_key(&a, "f", 5, &json!(2)), summary::content_key(&a, "f", 5, &json!(3)));
    assert_ne!(summary::history_key(&a, "p", "d1"), summary::history_key(&a, "p", "d2"));
}

#[test]
fn the_cache_drops_the_least_recently_used_by_count_and_bytes() {
    let mut cache = HydrationCache::new(2, 100);
    cache.insert("a".into(), Entry::content("a", &"x".repeat(10), None));
    cache.insert("b".into(), Entry::content("b", &"x".repeat(10), None));
    assert!(cache.get("a").is_some(), "a used again");
    let evicted = cache.insert("c".into(), Entry::content("c", &"x".repeat(10), None));
    assert_eq!(evicted, ["b"]);
    assert_eq!((cache.len(), cache.bytes()), (2, 20));
    let evicted = cache.insert("d".into(), Entry::content("d", &"x".repeat(95), None));
    assert_eq!(evicted.len(), 2, "over the byte cap: {evicted:?}");
    assert!(cache.peek("d").is_some(), "the entry just put in stays even alone over the cap");
    assert_eq!((cache.len(), cache.bytes()), (1, 95));
    cache.set_limits(10, 1000);
    cache.insert("e".into(), Entry::content("same", "1", None));
    cache.insert("f".into(), Entry::content("same", "2", None));
    cache.remove_artifact("same");
    assert_eq!(cache.len(), 1);
    cache.clear();
    assert!(cache.is_empty() && cache.bytes() == 0);
}
