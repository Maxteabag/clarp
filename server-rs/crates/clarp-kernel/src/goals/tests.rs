use super::*;

const VERA: Owner<'static> = Owner {
    agent_id: "a1",
    session: "vera",
};

fn world<'a>(now_ms: i64, ids: &'a mut dyn FnMut(usize) -> String) -> World<'a> {
    World {
        now_ms,
        native_session: "",
        queue_revision: 0,
        token_hex: ids,
        has_job: &|_, _| false,
    }
}

fn counter() -> impl FnMut(usize) -> String {
    let mut made = 0u64;
    move |bytes| {
        made += 1;
        format!("{made:0width$x}", width = bytes * 2)
    }
}

/// Does to the book what the Host does with a change: writes its record, takes it.
fn keep(book: &mut GoalBook, change: &Change, now: i64) -> GoalRecord {
    let record = book.record(change, now);
    let read: GoalRecord =
        serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(read, record, "a record is read as it was written");
    book.apply(&read);
    let mut kept = book.plan(&change.plan.plan_id).cloned().unwrap();
    kept.order = change.plan.order;
    assert_eq!(kept, change.plan, "the book has the plan the change left");
    record
}

fn a_goal(book: &mut GoalBook, ids: &mut dyn FnMut(usize) -> String) -> String {
    let goal = json!({ "outcome": "It is done", "criteria": ["It runs"], "limits": "None" });
    let items = json!([{ "id": "one", "title": "The first step" }]);
    let change = book
        .create(
            VERA,
            "ship",
            "Ship it",
            &items,
            Some(&goal),
            &mut world(1_000, ids),
        )
        .unwrap();
    keep(book, &change, 1_000);
    change.plan.plan_id
}

#[test]
fn a_goal_refusal_names_the_next_command_at_its_current_revision() {
    let mut ids = counter();
    let mut book = GoalBook::new();
    let made = book
        .create(
            VERA,
            "ship",
            "Ship it",
            &json!([
                { "id": "build", "title": "Build" },
                { "id": "note", "title": "Write a note", "required": false },
            ]),
            Some(
                &json!({ "outcome": "It is done", "criteria": ["It runs"], "limits": "None" }),
            ),
            &mut world(1_000, &mut ids),
        )
        .unwrap();
    keep(&mut book, &made, 1_000);
    let Plan {
        plan_id, revision, ..
    } = &made.plan;
    let build = format!("{plan_id}:build");
    assert_eq!(
        book.step(&build, None, "completed", None, 2_000)
            .unwrap_err()
            .0,
        format!(
            "revision required for durable goal {plan_id} (now revision {revision}): run `clarp-goal step {plan_id} {revision} build completed`"
        ),
    );
    assert_eq!(
        book.finish(plan_id, "completed", "", None, 2_000)
            .unwrap_err()
            .0,
        format!(
            "revision required for durable goal {plan_id} (now revision {revision}): run `clarp-goal complete {plan_id} {revision}`"
        ),
    );
    assert_eq!(
        book.finish(plan_id, "completed", "", Some(*revision), 2_000)
            .unwrap_err()
            .0,
        format!(
            "required work remains unresolved: build; settle each with `clarp-goal step {plan_id} {revision} ITEM completed` (or removed, with a reason)"
        ),
    );
    let built = book
        .step(&build, Some(*revision), "completed", None, 2_000)
        .unwrap();
    keep(&mut book, &built, 2_000);
    let running = book
        .step(
            &format!("{plan_id}:note"),
            Some(built.plan.revision),
            "in_progress",
            None,
            3_000,
        )
        .unwrap();
    keep(&mut book, &running, 3_000);
    let current = running.plan.revision;
    assert_eq!(
        book.finish(plan_id, "completed", "", Some(current), 4_000)
            .unwrap_err()
            .0,
        format!(
            "running work must be resolved or deferred before completion: note; `clarp-goal step {plan_id} {current} ITEM completed` (or deferred, with a reason)"
        ),
    );
    assert_eq!(book.plan(plan_id).unwrap().revision, current);
}

#[test]
fn a_goal_follows_the_conversation_its_host_carried_over() {
    let mut ids = counter();
    let mut book = GoalBook::new();
    let goal = json!({ "outcome": "It is done", "criteria": ["It runs"], "limits": "None" });
    let items = json!([{ "id": "one", "title": "The first step" }]);
    // Two goals made in the agent's conversation "old", and one made in another.
    let mut made = |book: &mut GoalBook, name: &str, native: &str, at: i64| {
        let mut seen = World {
            native_session: native,
            ..world(at, &mut ids)
        };
        let change = book
            .create(VERA, name, "Ship it", &items, Some(&goal), &mut seen)
            .unwrap();
        keep(book, &change, at);
        change.plan.plan_id
    };
    let first = made(&mut book, "ship", "old", 1_000);
    let second = made(&mut book, "mend", "old", 1_001);
    let other = made(&mut book, "else", "another", 1_002);
    let bound = |book: &GoalBook, id: &str| {
        let goal = book.plan(id).unwrap().goal.clone().unwrap();
        goal.fields.get("native_session_id").cloned()
    };
    assert_eq!(bound(&book, &first), Some(json!("old")));
    // A wake is out for the first as it stands, and one for the second as it stood before.
    let revision = book.plan(&first).unwrap().revision;
    for (id, waits_for) in [(&first, revision), (&second, revision - 1)] {
        let plan = Arc::make_mut(book.plans.get_mut(id.as_str()).unwrap());
        let goal = plan.goal.as_mut().unwrap();
        goal.continuation
            .insert("plan_revision".to_string(), json!(waits_for));
    }
    // Nothing to carry from, nothing to carry to, a conversation no goal is bound to:
    // nothing moves.
    assert!(book.carried("", "new", "why", 2_000).is_empty());
    assert!(book.carried("old", "", "why", 2_000).is_empty());
    assert!(book.carried("gone", "new", "why", 2_000).is_empty());
    let moved = book.carried("old", "new", "The tool let go of it", 2_000);
    let which: Vec<&str> = moved
        .iter()
        .map(|change| change.plan.plan_id.as_str())
        .collect();
    assert_eq!(which, [first.as_str(), second.as_str()]);
    // What is written down of it is read back as the same plans.
    for change in &moved {
        keep(&mut book, change, 2_000);
    }
    let plan = book.plan(&first).unwrap();
    let goal = plan.goal.as_ref().unwrap();
    assert_eq!((plan.revision, plan.updated_at), (revision + 1, 2_000));
    assert_eq!(goal.fields["native_session_id"], "new");
    // The wake that was out for the plan as it stood is the plan's still.
    assert_eq!(goal.continuation["plan_revision"], revision + 1);
    assert_eq!(
        goal.history.last().unwrap(),
        &json!({
            "at": 2_000, "kind": "rebind", "revision": revision + 1,
            "detail": {
                "reason": "The tool let go of it",
                "from_native_session_id": "old", "native_session_id": "new",
            },
        })
    );
    // One that was out for an earlier revision is as stale as it was.
    let goal = book.plan(&second).unwrap().goal.as_ref().unwrap();
    assert_eq!(goal.continuation["plan_revision"], revision - 1);
    assert_eq!(goal.fields["native_session_id"], "new");
    // A goal of another conversation stays where it is, and nothing follows twice.
    assert_eq!(bound(&book, &other), Some(json!("another")));
    assert!(book.carried("old", "new", "why", 3_000).is_empty());
}

#[test]
fn a_plan_that_moves_with_its_agent_is_the_same_plan_where_it_arrives() {
    // A plan with a goal, steps under steps, a checkpoint and a document, on one Host.
    let mut ids = counter();
    let mut there = GoalBook::new();
    let goal = json!({ "outcome": "It is done", "criteria": ["It runs"], "limits": "None" });
    let items = json!([
        { "id": "one", "title": "The first step", "subtasks": [{ "id": "one-a", "title": "A part of it" }] },
        { "id": "two", "title": "The second step" },
    ]);
    let change = there
        .create(
            VERA,
            "ship",
            "Ship it",
            &items,
            Some(&goal),
            &mut world(1_000, &mut ids),
        )
        .unwrap();
    keep(&mut there, &change, 1_000);
    let plan_id = change.plan.plan_id.clone();
    let revision = there.plan(&plan_id).unwrap().revision;
    let data = json!({
        "progress": "Half of it", "next_work": "The other half",
        "continuation": { "kind": "timer", "due_at": 9_000 },
        "documents": [{ "name": "notes.md", "format": "markdown", "content": "# Notes",
                        "document_revision": 0, "reason": "the first" }],
    });
    let change = there
        .act(
            &plan_id,
            revision,
            "checkpoint",
            &data,
            &mut world(2_000, &mut ids),
        )
        .unwrap();
    keep(&mut there, &change, 2_000);
    let shown = there.get(&plan_id, 5_000).unwrap();
    let document = there.read(&plan_id, "notes.md", None).unwrap();

    // It arrives with its agent: as it was shown there, it is shown here.
    let mut here = GoalBook::new();
    let arrived = here
        .taken_over(VERA, &shown, std::slice::from_ref(&document))
        .unwrap();
    let record = here.record(&arrived, 6_000);
    let read: GoalRecord =
        serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
    here.apply(&read);
    assert_eq!(here.get(&plan_id, 5_000).unwrap(), shown);
    assert_eq!(here.read(&plan_id, "notes.md", None).unwrap(), document);
    // And it goes on here from where it stood: the next change follows its revision.
    let revision = shown["revision"].as_i64().unwrap();
    let next = json!({ "progress": "All of it", "next_work": "Nothing",
                       "continuation": { "kind": "timer", "due_at": 20_000 } });
    let change = here
        .act(
            &plan_id,
            revision,
            "checkpoint",
            &next,
            &mut world(7_000, &mut ids),
        )
        .unwrap();
    assert_eq!(change.plan.revision, revision + 1);

    // What is not this agent's plan, or is here already, does not arrive.
    let other = Owner {
        agent_id: "b2",
        session: "omar",
    };
    let refused = GoalBook::new().taken_over(other, &shown, &[]).unwrap_err();
    assert_eq!(refused.0, "the plan is not this agent's");
    let again = here.taken_over(VERA, &shown, &[]).unwrap_err();
    assert_eq!(again.0, "the agent has this plan already");
}

#[test]
fn the_log_keeps_what_a_change_set_and_not_the_whole_goal_again() {
    let mut ids = counter();
    let mut book = GoalBook::new();
    let plan_id = a_goal(&mut book, &mut ids);
    let checkpoint = json!({ "progress": "Half way", "next_work": "The other half" });
    let change = book
        .act(
            &plan_id,
            0,
            "checkpoint",
            &checkpoint,
            &mut world(2_000, &mut ids),
        )
        .unwrap();
    let record = keep(&mut book, &change, 2_000);
    assert!(record.set.contains_key("checkpoint"));
    assert!(
        !record.set.contains_key("criteria"),
        "the criteria did not change"
    );
    assert!(matches!(&record.history, Grown::By(added) if added.len() == 1));
    assert!(record.items.is_empty(), "no step changed");

    let item = format!("{plan_id}:one");
    let change = book
        .step(&item, Some(1), "in_progress", None, 3_000)
        .unwrap();
    let record = keep(&mut book, &change, 3_000);
    assert!(record.set.is_empty() && record.continuation.is_none());
    assert_eq!(record.items.len(), 1);
}

#[test]
fn a_goal_carries_its_newest_history_and_counts_the_rest() {
    let mut ids = counter();
    let mut book = GoalBook::new();
    let plan_id = a_goal(&mut book, &mut ids);
    let checkpoint = json!({ "progress": "On", "next_work": "And on" });
    for revision in 0..(GOAL_HISTORY_LIMIT as i64 + 20) {
        let now = 2_000 + revision;
        let change = book
            .act(
                &plan_id,
                revision,
                "checkpoint",
                &checkpoint,
                &mut world(now, &mut ids),
            )
            .unwrap();
        let record = keep(&mut book, &change, now);
        assert!(matches!(&record.history, Grown::By(added) if added.len() == 1));
    }
    let goal = book.plan(&plan_id).unwrap().goal.as_ref().unwrap();
    assert_eq!(goal.history.len(), GOAL_HISTORY_LIMIT);
    assert_eq!(goal.history_offset, 21);
    let read = book.get(&plan_id, 9_000).unwrap();
    assert_eq!(read["goal"]["history_offset"], json!(21));
    assert_eq!(
        read["ledger"]["event_count"],
        json!(GOAL_HISTORY_LIMIT + 21)
    );
}

#[test]
fn a_checkpoints_history_entry_keeps_an_excerpt_and_the_goal_its_whole_texts() {
    let mut ids = counter();
    let mut book = GoalBook::new();
    let plan_id = a_goal(&mut book, &mut ids);
    let progress = "Ærlig fremgang. ".repeat(500);
    let next_work = "Then this. ".repeat(400);
    let checkpoint = json!({ "progress": progress, "next_work": next_work });
    let change = book
        .act(
            &plan_id,
            0,
            "checkpoint",
            &checkpoint,
            &mut world(2_000, &mut ids),
        )
        .unwrap();
    keep(&mut book, &change, 2_000);
    let goal = book.plan(&plan_id).unwrap().goal.as_ref().unwrap();
    // The goal keeps its current texts once, whole.
    assert_eq!(
        goal.fields["checkpoint"]["progress"],
        json!(progress.trim())
    );
    // What is stored of the entry is the excerpt, its size and its digest.
    let entry = &goal.history.last().unwrap()["detail"];
    for (name, text) in [
        ("progress", progress.trim()),
        ("next_work", next_work.trim()),
    ] {
        let kept = entry[name].as_str().unwrap();
        assert_eq!(kept.chars().count(), HISTORY_EXCERPT + 1, "{name}");
        assert!(kept.ends_with('…') && text.starts_with(kept.trim_end_matches('…')));
        assert_eq!(entry[format!("{name}_bytes")], json!(text.len()));
        let digest: String = Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(entry[format!("{name}_sha256")], json!(digest));
    }
    // The plan as it is read says the same, and is small.
    let read = book.get(&plan_id, 9_000).unwrap();
    let shown = &read["goal"]["history"].as_array().unwrap().last().unwrap()["detail"];
    assert_eq!(shown, entry);
    assert!(read.to_string().len() < progress.len() + next_work.len() + 4_000);
}

#[test]
fn a_checkpoint_that_names_its_own_digest_is_still_excerpted_under_the_hosts() {
    let mut ids = counter();
    let mut book = GoalBook::new();
    let plan_id = a_goal(&mut book, &mut ids);
    let progress = "p".repeat(HISTORY_EXCERPT * 3);
    let checkpoint = json!({
        "progress": progress, "next_work": "Then",
        "progress_sha256": "made-up", "progress_bytes": 1, "next_work_sha256": "made-up",
    });
    let change = book
        .act(
            &plan_id,
            0,
            "checkpoint",
            &checkpoint,
            &mut world(2_000, &mut ids),
        )
        .unwrap();
    keep(&mut book, &change, 2_000);
    let goal = book.plan(&plan_id).unwrap().goal.as_ref().unwrap();
    let entry = &goal.history.last().unwrap()["detail"];
    assert_eq!(
        entry["progress"].as_str().unwrap().chars().count(),
        HISTORY_EXCERPT + 1
    );
    assert_eq!(entry["progress_bytes"], json!(progress.len()));
    assert_eq!(entry["progress_sha256"], json!(sha256_hex(&progress)));
    assert!(entry.get("next_work_sha256").is_none(), "{entry}");
}

#[test]
fn an_entry_written_whole_before_is_read_as_an_excerpt_and_a_short_one_as_it_is() {
    let long = "x".repeat(HISTORY_EXCERPT + 1);
    let goal = Goal {
        history: vec![
            json!({ "kind": "checkpoint", "detail": { "progress": long, "next_work": "Short" } }),
            json!({ "kind": "created", "detail": { "outcome": "y".repeat(1_000) } }),
        ],
        ..Goal::default()
    };
    let read = goal.document();
    let first = &read["history"][0]["detail"];
    assert_eq!(
        first["progress"].as_str().unwrap().chars().count(),
        HISTORY_EXCERPT + 1
    );
    assert_eq!(first["progress_bytes"], json!(HISTORY_EXCERPT + 1));
    assert_eq!(first["next_work"], json!("Short"));
    assert!(first.get("next_work_bytes").is_none());
    // Only a checkpoint's two texts are cut.
    assert_eq!(read["history"][1], goal.history[1]);
    // What is stored is not changed by reading it.
    assert_eq!(goal.history[0]["detail"]["progress"], json!(long));
}

#[test]
fn a_history_that_did_not_only_grow_is_kept_whole() {
    let old = vec![json!(1), json!(2), json!(3)];
    let longer = [json!(1), json!(2), json!(3), json!(4)];
    let grown = Grown::between((&old[..], 0), (&longer[..], 0), 10);
    assert_eq!(grown, Grown::By(vec![json!(4)]));
    let rewritten = vec![json!(1), json!("two"), json!(3), json!(4)];
    let grown = Grown::between((&old[..], 0), (&rewritten[..], 0), 10);
    assert_eq!(grown, Grown::To(rewritten.clone(), 0));
    let shorter = vec![json!(3)];
    let grown = Grown::between((&old[..], 0), (&shorter[..], 0), 10);
    assert_eq!(grown, Grown::To(shorter.clone(), 0));
    let mut entries = old.clone();
    let mut offset = 0;
    Grown::By(vec![json!(4), json!(5)]).onto(&mut entries, &mut offset, 4);
    assert_eq!(entries, vec![json!(2), json!(3), json!(4), json!(5)]);
    assert_eq!(offset, 1);
}

#[test]
fn a_new_plan_keeps_the_given_statuses_of_steps_and_subtasks() {
    let book = GoalBook::new();
    let mut ids = counter();
    let items = json!([
        { "title": "Build", "status": "in_progress", "subtasks": [
            { "title": "Prepare", "status": "completed" },
            { "title": "Compile" }
        ] },
        { "title": "Release", "status": "blocked" }
    ]);
    let plan = book
        .create(
            VERA,
            "build",
            "Build",
            &items,
            None,
            &mut world(1_000, &mut ids),
        )
        .unwrap()
        .plan;
    let state: Vec<_> = plan
        .items
        .iter()
        .map(|item| (item.status.as_str(), item.started_at, item.completed_at))
        .collect();
    assert_eq!(
        state,
        [
            ("in_progress", Some(1_000), None),
            ("completed", None, Some(1_000)),
            ("pending", None, None),
            ("blocked", None, None),
        ]
    );
    for (item, error) in [
        (
            json!({"title": "Step", "status": "unknown"}),
            "invalid task status",
        ),
        (
            json!({"title": "Step", "status": "skipped"}),
            "omitted work requires a reason",
        ),
    ] {
        let refused = book.create(
            VERA,
            "bad",
            "Bad",
            &json!([item]),
            None,
            &mut world(2_000, &mut ids),
        );
        assert_eq!(refused.unwrap_err().to_string(), error);
    }
}

#[test]
fn a_plan_without_a_goal_is_done_when_its_steps_are() {
    let mut ids = counter();
    let mut book = GoalBook::new();
    let items = json!([{ "id": "one", "title": "The only step" }]);
    let change = book
        .create(
            VERA,
            "",
            "A list",
            &items,
            None,
            &mut world(1_000, &mut ids),
        )
        .unwrap();
    keep(&mut book, &change, 1_000);
    let plan_id = change.plan.plan_id.clone();
    assert_eq!(plan_id, "a1:work:00000001");
    let item = format!("{plan_id}:one");
    let change = book.step(&item, None, "completed", None, 2_000).unwrap();
    let record = keep(&mut book, &change, 2_000);
    assert_eq!(change.plan.status, "completed");
    assert!(matches!(&record.plan_history, Grown::By(added) if added.len() == 1));
    let read = book.get(&plan_id, 3_000).unwrap();
    assert_eq!(read["legacy"], json!(true));
    assert_eq!(read["goal"], Value::Null);
    assert_eq!(
        book.show(3_000),
        json!({}),
        "nothing is being worked any more"
    );
}

#[test]
fn reverse_goal_replay_matches_forward_apply_exactly() {
    let mut ids = counter();
    let mut forward = GoalBook::new();
    let mut records: Vec<(u64, String, Vec<u8>)> = Vec::new();
    let mut seq = 1u64;
    let mut push_change = |book: &mut GoalBook, change: &Change, now: i64| {
        let rec = book.record(change, now);
        let bytes = serde_json::to_vec(&rec).unwrap();
        records.push((seq, rec.plan_id.clone(), bytes));
        seq += 1;
        book.apply(&rec);
    };

    // Plan 1: durable goal with > GOAL_HISTORY_LIMIT checkpoints, documents, and replan.
    let goal_spec = json!({
        "outcome": "Ship fast",
        "criteria": ["Fast boot", "Low RSS"],
        "limits": "No regressions"
    });
    let c1 = forward
        .create(
            VERA,
            "alpha",
            "Alpha",
            &json!([
                {"id": "s1", "title": "First"},
                {"id": "s2", "title": "Second"},
            ]),
            Some(&goal_spec),
            &mut world(1_000, &mut ids),
        )
        .unwrap();
    let p1 = c1.plan.plan_id.clone();
    push_change(&mut forward, &c1, 1_000);

    // Plan 2: legacy plan without a goal (plan_history).
    let c2 = forward
        .create(
            VERA,
            "legacy",
            "Legacy list",
            &json!([{"id": "only", "title": "Do it"}]),
            None,
            &mut world(1_005, &mut ids),
        )
        .unwrap();
    let p2 = c2.plan.plan_id.clone();
    push_change(&mut forward, &c2, 1_005);

    let step_p2 = forward
        .step(&format!("{p2}:only"), None, "completed", None, 1_010)
        .unwrap();
    push_change(&mut forward, &step_p2, 1_010);

    // Overflow GOAL_HISTORY_LIMIT on Plan 1 with checkpoints and documents.
    let mut doc_rev: i64 = 0;
    for rev in 0..(GOAL_HISTORY_LIMIT as i64 + 15) {
        let now = 2_000 + rev;
        let mut cp = json!({
            "progress": format!("progress-{rev}-{}", "x".repeat(400)),
            "next_work": format!("next-{rev}"),
        });
        if rev % 50 == 0 {
            let doc = json!({
                "name": "notes",
                "format": "markdown",
                "content": format!("rev {rev}"),
                "reason": "update",
                "document_revision": doc_rev,
            });
            doc_rev += 1;
            cp["documents"] = json!([doc]);
        }
        let ch = forward
            .act(&p1, rev, "checkpoint", &cp, &mut world(now, &mut ids))
            .unwrap();
        push_change(&mut forward, &ch, now);
    }

    let mut replay = GoalReplay::new();
    for (s, pid, bytes) in records.iter().rev() {
        replay
            .feed_newest_first(*s, Some(pid.as_str()), bytes)
            .unwrap();
    }
    let (reversed, older_imports) = replay.finish();
    assert_eq!(reversed, forward);
    assert!(older_imports.is_empty());
}

#[test]
fn dormant_slim_shrinks_snapshot_preserves_digest_and_reads_legacy_v1() {
    let mut book = GoalBook::new();
    let mut n = 0usize;
    let mut ids = |len: usize| {
        n += 1;
        format!("{n:0>width$x}", width = len * 2)
    };
    let mut now = 1_000_i64;
    let owner = Owner {
        agent_id: "ag-slim",
        session: "slim-session",
    };

    // Plan 1: completed durable goal with 80 checkpoints, large step details, and 5 large documents.
    let c1 = book
        .create(
            owner,
            "completed-work",
            "Completed Heavy Goal",
            &json!([
                {"id": "step-1", "title": "Build subsystem", "detail": "D".repeat(1_500)},
                {"id": "step-2", "title": "Verify rollout", "detail": "E".repeat(1_500)},
            ]),
            Some(&json!({
                "outcome": "Deliver full subsystem with verified metrics ".to_string() + &"O".repeat(220),
                "limits": "Zero downtime ".to_string() + &"L".repeat(220),
                "criteria": ["All checks pass", "Latency under budget"],
                "enroll": false,
            })),
            &mut world(now, &mut ids),
        )
        .unwrap();
    let p1 = c1.plan.plan_id.clone();
    keep(&mut book, &c1, now);

    for i in 0..80_i64 {
        now += 100;
        let rev = book.plan(&p1).unwrap().revision;
        let ch = book
            .act(
                &p1,
                rev,
                "checkpoint",
                &json!({
                    "progress": format!("Iteration {i}: {}", "P".repeat(600)),
                    "next_work": format!("Next {i}: {}", "N".repeat(400)),
                }),
                &mut world(now, &mut ids),
            )
            .unwrap();
        keep(&mut book, &ch, now);
    }
    for doc_rev in 0..5_i64 {
        now += 50;
        let rev = book.plan(&p1).unwrap().revision;
        let ch = book
            .act(
                &p1,
                rev,
                "document",
                &json!({
                    "name": "architecture",
                    "format": "markdown",
                    "content": format!("# Architecture rev {doc_rev}\n{}", "B".repeat(12_000)),
                    "reason": format!("rev {doc_rev}"),
                    "document_revision": doc_rev,
                }),
                &mut world(now, &mut ids),
            )
            .unwrap();
        keep(&mut book, &ch, now);
    }
    for step in ["step-1", "step-2"] {
        now += 20;
        let rev = book.plan(&p1).unwrap().revision;
        let ch = book
            .step(
                &format!("{p1}:{step}"),
                Some(rev),
                "completed",
                Some("done"),
                now,
            )
            .unwrap();
        keep(&mut book, &ch, now);
    }
    now += 20;
    let rev = book.plan(&p1).unwrap().revision;
    let ch = book
        .act(
            &p1,
            rev,
            "checkpoint",
            &json!({
                "progress": "All criteria verified",
                "next_work": "Complete",
                "evidence": {
                    "criterion-1": "CI green",
                    "criterion-2": "p99 4ms",
                },
            }),
            &mut world(now, &mut ids),
        )
        .unwrap();
    keep(&mut book, &ch, now);
    now += 20;
    let rev = book.plan(&p1).unwrap().revision;
    let ch = book.finish(&p1, "completed", "", Some(rev), now).unwrap();
    keep(&mut book, &ch, now);

    // Plan 2: paused enrolled goal with continuation and checkpoints.
    now += 50;
    let c2 = {
        let mut bound_world = World {
            now_ms: now,
            native_session: "native-1",
            queue_revision: 0,
            token_hex: &mut ids,
            has_job: &|_, _| false,
        };
        book.create(
            owner,
            "paused-work",
            "Paused Goal",
            &json!([{"id": "s1", "title": "Research", "detail": "R".repeat(800)}]),
            Some(&json!({
                "outcome": "Finish research",
                "limits": "Stay scoped",
                "criteria": ["Report written"],
                "enroll": true,
            })),
            &mut bound_world,
        )
        .unwrap()
    };
    let p2 = c2.plan.plan_id.clone();
    keep(&mut book, &c2, now);
    for i in 0..40_i64 {
        now += 50;
        let rev = book.plan(&p2).unwrap().revision;
        let ch = book
            .act(
                &p2,
                rev,
                "checkpoint",
                &json!({
                    "progress": format!("Paused progress {i}: {}", "X".repeat(500)),
                    "next_work": "Wait for review",
                }),
                &mut world(now, &mut ids),
            )
            .unwrap();
        keep(&mut book, &ch, now);
    }
    now += 50;
    let rev = book.plan(&p2).unwrap().revision;
    let ch = book
        .act(
            &p2,
            rev,
            "pause",
            &json!({"reason": "waiting on owner"}),
            &mut world(now, &mut ids),
        )
        .unwrap();
    keep(&mut book, &ch, now);

    let full_snap = book.to_snapshot();
    let full_json = serde_json::to_vec(&full_snap).unwrap();
    assert!(!book.is_dehydrated());
    assert!(!full_snap.documents_dehydrated);

    // Full snapshot JSON must not contain dehydration markers so log compaction stays untouched.
    let full_text = std::str::from_utf8(&full_json).unwrap();
    assert!(!full_text.contains("documents_dehydrated"));
    assert!(!full_text.contains("history_summary"));
    assert!(!full_text.contains("\"dehydrated\""));

    let slim = book.to_dormant_slim();
    assert!(slim.is_dehydrated());
    assert!(slim.documents_are_dehydrated());
    assert!(slim.plan_needs_hydration(&p1));
    assert!(slim.plan_needs_hydration(&p2));
    assert!(slim.has_active_or_paused());
    assert!(slim.active_or_paused_needs_hydration());
    assert_eq!(
        slim,
        slim.to_dormant_slim(),
        "to_dormant_slim must be idempotent"
    );

    let slim_snap = slim.to_snapshot();
    let slim_json = serde_json::to_vec(&slim_snap).unwrap();
    assert!(
        slim_json.len() * 5 <= full_json.len(),
        "expected >=80% reduction: full={} slim={}",
        full_json.len(),
        slim_json.len()
    );

    // Round-trip through JSON preserves exact history_omitted count, last_at, and h1 digest.
    let roundtripped = GoalBook::from_snapshot(serde_json::from_slice(&slim_json).unwrap());
    assert_eq!(roundtripped, slim);
    for pid in [&p1, &p2] {
        let full_goal_doc = book.plan(pid).unwrap().goal.as_ref().unwrap().document();
        let full_history = &full_goal_doc["history"];
        let expected_entries = full_history.as_array().unwrap();
        let expected_last_at = expected_entries.last().and_then(|e| e.get("at")).cloned();
        let expected_digest =
            format!("h1:{}", sha256_hex(&crate::python::canonical(full_history)));
        let slim_goal_doc = roundtripped
            .plan(pid)
            .unwrap()
            .goal
            .as_ref()
            .unwrap()
            .document();
        assert!(slim_goal_doc.get("history").is_none());
        assert_eq!(
            slim_goal_doc["history_omitted"],
            json!({
                "reason": "summary",
                "count": expected_entries.len(),
                "last_at": expected_last_at,
                "digest": expected_digest,
            })
        );
        // Step titles & statuses stay intact for /intentions and heartbeat.
        let full_items = &book.plan(pid).unwrap().items;
        let slim_items = &roundtripped.plan(pid).unwrap().items;
        assert_eq!(full_items.len(), slim_items.len());
        for (f, s) in full_items.iter().zip(slim_items.iter()) {
            assert_eq!(f.item_id, s.item_id);
            assert_eq!(f.title, s.title);
            assert_eq!(f.status, s.status);
            assert!(s.detail.is_empty());
        }
    }
    // Paused goal preserves continuation state for request_tool / next_due.
    assert_eq!(
        roundtripped
            .plan(&p2)
            .unwrap()
            .goal
            .as_ref()
            .unwrap()
            .continuation,
        book.plan(&p2).unwrap().goal.as_ref().unwrap().continuation
    );
    // Legacy v1 snapshot JSON (lacking new optional fields) deserializes cleanly.
    let v1_loaded = GoalBook::from_snapshot(serde_json::from_slice(&full_json).unwrap());
    assert_eq!(v1_loaded, book);
    assert!(!v1_loaded.is_dehydrated());
}
