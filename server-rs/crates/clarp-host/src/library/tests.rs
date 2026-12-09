use super::cache::{ScopedArtifactsEntry, evict_bounded_vec, inbox_snapshot_revision};
use super::decision_routes::approval_options;
use super::pages::represented;
use super::wire_rows::WireArtifactRow;
use super::*;

/// How deep a body of an ordinary route (`POST /decisions`, `/decisions/<id>/...`,
/// `/artifacts/<id>` for a kind other than a render spec) may nest, measured through its
/// reader: the outermost container is the first level. serde_json stops by its own limit,
/// below the 512 levels of the render spec's reader (`docs/differences.md`).
#[test]
fn an_ordinary_body_is_read_to_serde_jsons_depth_and_refused_below_it() {
    // `{"a":0}`, `{"a":[0]}`, `{"a":[[0]]}`: the object and the lists inside it.
    let nested = |levels: usize| {
        let inner = levels - 1;
        format!("{{\"a\":{}0{}}}", "[".repeat(inner), "]".repeat(inner))
    };
    let deepest = (1..=600)
        .take_while(|levels| object(nested(*levels).as_bytes()).is_ok())
        .last();
    assert_eq!(deepest, Some(127));
    let refused = object(nested(128).as_bytes()).unwrap_err();
    assert_eq!(
        (refused.status(), refused.message()),
        (StatusCode::BAD_REQUEST, "json object required")
    );
}

#[test]
fn a_list_leaves_a_plans_history_out_and_says_what_it_left_out() {
    let row = json!({
        "artifact_id": "a1", "type": "plan", "payload": { "plan_id": "p" },
        "plan": { "plan_id": "p", "goal": { "outcome": "x", "history": [
            { "at": 5, "kind": "created" }, { "at": 9, "kind": "step" },
        ] } },
    });
    assert_eq!(represented(row.clone(), ""), row);
    let flat = represented(row.clone(), "flat-v1");
    assert!(flat.get("payload").is_none());
    assert_eq!(flat["plan"]["goal"]["history"].as_array().unwrap().len(), 2);
    let summary = represented(row, "summary-v1");
    let goal = &summary["plan"]["goal"];
    assert!(goal.get("history").is_none());
    let left_out = &goal["history_omitted"];
    assert_eq!(
        (
            &left_out["reason"],
            &left_out["count"],
            &left_out["last_at"]
        ),
        (&json!("summary"), &json!(2), &json!(9))
    );
    let digest = left_out["digest"].as_str().unwrap();
    assert!(
        digest.starts_with("h1:") && digest.len() == 3 + 64,
        "{digest}"
    );
    // An artifact that is no plan has nothing to leave out.
    let plain = represented(json!({ "artifact_id": "a2", "payload": {} }), "summary-v1");
    assert_eq!(plain, json!({ "artifact_id": "a2" }));
}

#[test]
fn a_field_is_read_as_the_text_it_is() {
    let data = object(br#"{"title": "T", "count": 3, "none": null, "empty": ""}"#).unwrap();
    assert_eq!(said(&data, "title", "x"), "T");
    assert_eq!(said(&data, "count", "x"), "3");
    assert_eq!(said(&data, "none", "x"), "x");
    assert_eq!(said(&data, "empty", "x"), "x");
    assert_eq!(said(&data, "absent", "x"), "x");
    assert!(object(b"[1]").is_err());
    assert!(whole(&data, "count").is_ok());
    assert!(whole(&data, "title").is_err());
}

#[test]
fn an_approval_offers_the_cards_yes_and_no_or_yes_and_no() {
    assert_eq!(
        approval_options("Ship it", " "),
        vec![
            serde_json::json!({"id": "accepted", "label": "Ship it"}),
            serde_json::json!({"id": "rejected", "label": "No"}),
        ]
    );
    assert_eq!(approval_options("", "")[0]["label"], "Yes");
}

#[test]
fn single_pass_clock_tag_matches_reference_tagger_and_exact_digest() {
    let cases: &[&[u8]] = &[
        br#"{"artifacts":[]}"#,
        br#"{"artifacts":[{"server_now":1700000000123,"elapsed_ms":42,"title":"a"}]}"#,
        br#"{"artifacts":[{"server_now": -99,"elapsed_ms": null,"server_now":0}]}"#,
        br#"{"artifacts":[{"text":"quote \" here","elapsed_ms":   999999}]}"#,
    ];
    for &limited in &[false, true] {
        let caller = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited,
        };
        for body in cases {
            let (tag, exact) = crate::tagged::tag_and_exact_ignoring_clock(&caller, body);
            assert_eq!(tag, crate::tagged::tag_ignoring_clock_fields(&caller, body));
            assert_eq!(exact, crate::tagged::body_exact_digest(body));
        }
    }
    // Two bodies differing only in server_now and elapsed_ms share an ETag but differ in exact digest.
    let a = br#"{"artifacts":[{"server_now":100,"elapsed_ms":1}]}"#;
    let b = br#"{"artifacts":[{"server_now":200,"elapsed_ms":9999}]}"#;
    let owner = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Owner,
        limited: false,
    };
    let (tag_a, exact_a) = crate::tagged::tag_and_exact_ignoring_clock(&owner, a);
    let (tag_b, exact_b) = crate::tagged::tag_and_exact_ignoring_clock(&owner, b);
    assert_eq!(tag_a, tag_b);
    assert_ne!(exact_a, exact_b);
}

#[test]
fn wire_artifact_row_matches_reference_public_and_represented_across_representations() {
    let goals = GoalBook::default();
    let page_html = "<html><body><h1>Report</h1></body></html>";
    let page = Page::of(page_html);
    let mut payload = Map::new();
    payload.insert("version".to_owned(), json!("v1"));
    payload.insert("read_only".to_owned(), json!(true));
    payload.insert("answer_schema".to_owned(), reports::read_only_schema());
    let html_artifact = Artifact {
        artifact_id: "art-html-1".to_owned(),
        agent_id: "agent-1".to_owned(),
        session: "sess-1".to_owned(),
        kind: "html_form".to_owned(),
        title: "My \"Quoted\" Report\nLine2".to_owned(),
        summary: "Summary".to_owned(),
        status: "ready".to_owned(),
        reference_id: String::new(),
        payload,
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_001_000,
        completed_at: None,
        deleted_at: None,
        archived_at: None,
        pinned_at: Some(1_700_000_002_000),
        decision: None,
        page: Some(page),
        revisions: Vec::new(),
        submissions: Vec::new(),
        taken_back: Vec::new(),
        source_trace_id: "tr-1".to_owned(),
    };
    for repr in ["", "flat-v1", "summary-v1"] {
        let mut expected = html_artifact.public("Maximus", &goals, 1_700_000_005_000);
        expected["attention_bucket"] = json!("review");
        let named = reports::named_page(&mut expected).unwrap();
        let mut expected = represented(expected, repr);
        if repr == "summary-v1" {
            reports::without_page(&mut expected, &named);
        } else {
            reports::with_page(&mut expected, page_html);
        }
        let wire = WireArtifactRow {
            artifact: &html_artifact,
            persona: "Maximus",
            goals: &goals,
            now_ms: 1_700_000_005_000,
            representation: repr,
            full: false,
            capable: render_spec::Access::default(),
            page_content: (repr != "summary-v1").then_some(page_html),
            attention_bucket: Some("review"),
            hydrated_plan: None,
        };
        let actual: Value =
            serde_json::from_slice(&serde_json::to_vec(&wire).unwrap()).unwrap();
        assert_eq!(actual, expected, "representation={repr}");
    }

    // Verify streaming inbox_snapshot_revision matches clarp_kernel::artifacts::updates::page.
    let book = ArtifactBook::from_artifacts(vec![html_artifact.clone()]);
    let shelf = Shelf {
        maker: Maker {
            agent_id: "agent-1",
            session: "sess-1",
            persona: "Maximus",
        },
        artifacts: &book,
        goals: &goals,
    };
    let reference = updates::page(&[shelf], 100, "", 1_700_000_005_000).unwrap();
    let streaming = inbox_snapshot_revision(&[("Maximus", &html_artifact, "review")]);
    assert_eq!(streaming, reference.snapshot_revision);
}

#[test]
fn library_cache_eviction_enforces_total_byte_budget() {
    let mut entries: Vec<usize> = vec![6 << 20, 6 << 20];
    evict_library_vec(&mut entries, 6 << 20, |len| *len);
    assert_eq!(entries, vec![6 << 20]);
    let mut many: Vec<usize> = vec![1024; LIBRARY_CACHE_MAX];
    evict_library_vec(&mut many, 1024, |len| *len);
    assert_eq!(many.len(), LIBRARY_CACHE_MAX - 1);

    // Scoped non-owner cache enforces its own tighter entry + byte caps.
    let mut scoped: Vec<usize> = vec![2 << 20, 2 << 20];
    evict_bounded_vec(
        &mut scoped,
        SCOPED_LIBRARY_CACHE_MAX,
        SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES,
        2 << 20,
        |len| *len,
    );
    assert_eq!(scoped, vec![2 << 20]);
    let mut scoped_many: Vec<usize> = vec![512; SCOPED_LIBRARY_CACHE_MAX];
    evict_bounded_vec(
        &mut scoped_many,
        SCOPED_LIBRARY_CACHE_MAX,
        SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES,
        512,
        |len| *len,
    );
    assert_eq!(scoped_many.len(), SCOPED_LIBRARY_CACHE_MAX - 1);
}

#[test]
fn scoped_artifacts_entries_never_share_across_privacy_scopes() {
    let dir = Arc::new(Directory::default());
    let key = ArtifactsCacheKey {
        limited: false,
        capable: render_spec::Access::default(),
        representation: String::new(),
        full: false,
        session: String::new(),
        agent_id: String::new(),
        kind: String::new(),
        search: String::new(),
        created_from: None,
        created_to: None,
        limit: 200,
        offset: 0,
        by_creation: false,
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
    let entries = [ScopedArtifactsEntry {
        caller: agent_a.clone(),
        key: key.clone(),
        directory: Arc::downgrade(&dir),
        books: BookWatch::Scoped(Vec::new()),
        etag: "tag-a".into(),
        exact_digest: crate::tagged::ExactDigest([1u8; 16]),
        body: axum::body::Bytes::from_static(br#"{"artifacts":[{"title":"secret-a"}]}"#),
        cached_at_ms: 1000,
        ttl_ms: 5000,
        etag_ttl_ms: 60_000,
    }];
    let matches = |caller: &crate::tagged::Caller| {
        entries.iter().any(|entry| {
            entry.caller == *caller && entry.key == key && weak_arc_eq(&entry.directory, &dir)
        })
    };
    assert!(matches(&agent_a));
    assert!(!matches(&agent_b));
    assert!(!matches(&unknown));
}
