//! Safe `log.db` compaction definitions and consolidated `kind::GOAL` snapshot builder.
//!
//! Every compaction rule here is strictly replay-equivalent:
//! - `SUPERSEDED_KEYED_KINDS`: last-write-wins keyed records (`kind::ARTIFACT`,
//!   `kind::GOAL_LEDGER` duplicate keys such as `ledger/next`, `ledger/tail/*`,
//!   `ledger/bookkeeping/applied/*`, `ledger/applied/*`, `ledger/delegation/*`). Unique
//!   `ledger/event/*`, `ledger/id/*`, and `ledger/bookkeeping/once/*` keys have no duplicates and
//!   are never removed.
//! - `kind::GOAL`: multi-row delta chains per `g-<plan_id>` collapse into one consolidated
//!   [`GoalRecord`] placed at the plan's original earliest `seq` (preserving `plan.order`), plus a
//!   minimal no-op delta at `MAX(seq)` only when that plan's newest row is the log's tail. Both
//!   reverse replay (`GoalReplay`) and forward replay (`GoalBook::apply`) reconstruct the exact
//!   same [`GoalBook`].

use clarp_kernel::goals::{GoalBookSnapshot, GoalRecord, GoalReplay, Grown};
use clarp_kernel::journal::kind;
use clarp_ports::log::{AgentLog, Kinds, Seq};

use crate::ActorError;

/// Keyed item kinds whose older duplicate rows (strictly older `seq` sharing `(kind, key)` where
/// `key IS NOT NULL`) are provably superseded by the newest row for that key.
pub const SUPERSEDED_KEYED_KINDS: &[u16] = &[kind::ARTIFACT, kind::GOAL_LEDGER];

/// Keyed delta-chain kind and required key prefix for consolidated goal snapshot compaction.
pub const CONSOLIDATED_GOAL_KIND: (u16, &str) = (kind::GOAL, "g-");

/// Serialized JSON bodies produced for one plan's consolidated `kind::GOAL` compaction.
#[derive(Debug, Clone)]
pub struct GoalCompactionBodies {
    /// Complete consolidated [`GoalRecord`] written onto the plan's earliest `seq`.
    pub consolidated: Vec<u8>,
    /// Minimal no-op delta [`GoalRecord`] written onto `MAX(seq)` when the plan's newest row is
    /// the log's overall tail, preserving `last_seq()` without double-applying state.
    pub noop_tail: Option<Vec<u8>>,
}

/// Replays only `kind::GOAL` items from a committed read-only log into a [`GoalBookSnapshot`]
/// using the same reverse [`GoalReplay`] as [`crate::Actor::open`], without waking an actor or
/// loading any other book.
pub fn replay_goal_snapshot(log: &dyn AgentLog) -> Result<GoalBookSnapshot, ActorError> {
    const WINDOW: usize = 512;
    let mut goal_replay = GoalReplay::new();
    let mut goal_before = Seq::MAX;
    loop {
        let page = log.read_before(goal_before, Kinds::only(kind::GOAL), WINDOW)?;
        let Some(oldest) = page.first() else {
            break;
        };
        let done = page.len() < WINDOW;
        goal_before = oldest.seq;
        for item in page.into_iter().rev() {
            let hint = item.key.as_deref().and_then(|k| k.strip_prefix("g-"));
            goal_replay
                .feed_newest_first(item.seq, hint, &item.body)
                .map_err(|error| {
                    ActorError::Corrupt(format!(
                        "log item {} is not the record its kind {} says: {error}",
                        item.seq,
                        kind::GOAL
                    ))
                })?;
        }
        if done {
            break;
        }
    }
    let (goals, _) = goal_replay.finish();
    Ok(goals.to_snapshot())
}

/// Builds consolidated `kind::GOAL` JSON payload(s) for `key` (`"g-<plan_id>"`) from an in-memory
/// [`GoalBookSnapshot`]. Returns `Ok(None)` when the key does not match a known plan.
pub fn build_goal_compaction_bodies(
    snapshot: &GoalBookSnapshot,
    key: &str,
    need_noop_tail: bool,
) -> Result<Option<GoalCompactionBodies>, ActorError> {
    let Some(plan_id) = key.strip_prefix(CONSOLIDATED_GOAL_KIND.1) else {
        return Ok(None);
    };
    let Some(plan) = snapshot.plans.get(plan_id) else {
        return Ok(None);
    };
    let accounting = snapshot
        .accounting
        .get(plan_id)
        .cloned()
        .unwrap_or_default();
    let documents = snapshot
        .documents
        .iter()
        .filter(|doc| doc.plan_id == plan_id)
        .cloned()
        .collect();
    let consolidated_record = GoalRecord {
        accounting: Some(accounting),
        at_ms: plan.updated_at,
        plan_id: plan.plan_id.clone(),
        agent_id: plan.agent_id.clone(),
        session: plan.session.clone(),
        title: plan.title.clone(),
        status: plan.status.clone(),
        created_at: plan.created_at,
        updated_at: plan.updated_at,
        completed_at: plan.completed_at,
        revision: plan.revision,
        recovery_enabled: plan.recovery_enabled,
        event_count: plan.event_count,
        last_event_at: plan.last_event_at,
        subgoals: plan.subgoals.clone(),
        goal: plan.goal.is_some(),
        set: plan
            .goal
            .as_ref()
            .map_or_else(serde_json::Map::new, |g| g.fields.clone()),
        unset: Vec::new(),
        continuation: plan.goal.as_ref().map(|g| g.continuation.clone()),
        history: match plan.goal.as_ref() {
            Some(g) if g.history_offset > 0 || !g.history.is_empty() => {
                Grown::To(g.history.clone(), g.history_offset)
            }
            _ => Grown::default(),
        },
        plan_history: if plan.history.is_empty() {
            Grown::default()
        } else {
            Grown::To(plan.history.clone(), 0)
        },
        items: plan.items.clone(),
        documents,
    };
    let consolidated = serde_json::to_vec(&consolidated_record)
        .map_err(|e| ActorError::Corrupt(format!("encode consolidated goal {plan_id}: {e}")))?;

    let noop_tail = if need_noop_tail {
        let noop_record = GoalRecord {
            accounting: None,
            at_ms: plan.updated_at,
            plan_id: plan.plan_id.clone(),
            agent_id: plan.agent_id.clone(),
            session: plan.session.clone(),
            title: plan.title.clone(),
            status: plan.status.clone(),
            created_at: plan.created_at,
            updated_at: plan.updated_at,
            completed_at: plan.completed_at,
            revision: plan.revision,
            recovery_enabled: plan.recovery_enabled,
            event_count: plan.event_count,
            last_event_at: plan.last_event_at,
            subgoals: Vec::new(),
            goal: plan.goal.is_some(),
            set: serde_json::Map::new(),
            unset: Vec::new(),
            continuation: None,
            history: Grown::default(),
            plan_history: Grown::default(),
            items: Vec::new(),
            documents: Vec::new(),
        };
        let encoded = serde_json::to_vec(&noop_record)
            .map_err(|e| ActorError::Corrupt(format!("encode noop goal tail {plan_id}: {e}")))?;
        Some(encoded)
    } else {
        None
    };

    Ok(Some(GoalCompactionBodies {
        consolidated,
        noop_tail,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use clarp_backend::scripted::Scripted;
    use clarp_codec::standard_set;
    use clarp_kernel::artifacts::{
        Artifact, ArtifactBook, Ctx as ArtifactCtx, Maker, New as NewArt,
    };
    use clarp_kernel::goals::{GoalBook, GoalRecord, Owner, World};
    use clarp_kernel::journal::kind;
    use clarp_ports::log::{Kinds, LogEngine, LogError};
    use clarp_store_sqlite::{CompactLogSpec, ConsolidatedKeyPayload, SqliteEngine, compact_log};
    use serde_json::json;

    use super::*;
    use crate::{Actor, Kept, Profile};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "clarp-actor-compact-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_profile(root: &std::path::Path) -> Profile {
        Profile {
            agent_id: "a1".to_string(),
            session: "compactor".to_string(),
            conversation_id: "conv-1".to_string(),
            dir: root.join("agents/a1"),
            run_dir: root.join("run"),
            cwd: root.join("work"),
            model: None,
            effort: None,
            told: None,
            tool_env: vec![("CLARP_HOST_ADDR".to_string(), "127.0.0.1:1".to_string())],
            stop_grace_ms: 3_000,
            keep_spools: false,
            accounts: clarp_kernel::recovery::Accounts::None,
            epoch: "epoch-test".to_string(),
            hides_coordination: true,
        }
    }

    #[test]
    fn goal_and_ledger_compaction_preserves_exact_forward_and_reverse_replay() {
        let scratch = Scratch::new("replay-equiv");
        let profile = test_profile(&scratch.0);
        let codecs = standard_set("zstd").unwrap();
        let engine = SqliteEngine::new();
        let backend = Arc::new(Scripted::echo());

        let log = engine.open(&profile.dir, codecs.clone()).unwrap();
        let (mut actor, _) = Actor::open(profile.clone(), backend.clone(), log, 1_000).unwrap();

        let owner = Owner {
            agent_id: "a1",
            session: "compactor",
        };
        let mut seq_hex = 0u64;
        let mut next_hex = |bytes: usize| {
            seq_hex += 1;
            format!("{seq_hex:0width$x}", width = bytes * 2)
        };

        // Plan 1: durable goal with criteria, steps, documents (2 revisions), and >210 checkpoints
        // so goal history overflows GOAL_HISTORY_LIMIT (200) and history_offset > 0.
        let mut now = 2_000_i64;
        let goal_change = {
            let mut world = World {
                now_ms: now,
                native_session: "native-1",
                queue_revision: 0,
                token_hex: &mut next_hex,
                has_job: &|_, _| false,
            };
            actor
                .goals()
                .create(
                    owner,
                    "primary",
                    "Primary Goal",
                    &json!([
                        {"title": "Step One"},
                        {"title": "Step Two"}
                    ]),
                    Some(&json!({
                        "outcome": "Ship log.db compaction safely",
                        "limits": "Zero data loss",
                        "criteria": ["All tests pass", "Disk shrinks"],
                        "enroll": true
                    })),
                    &mut world,
                )
                .unwrap()
        };
        let plan1_id = goal_change.plan.plan_id.clone();
        actor
            .keep(
                &Kept {
                    goal: Some(&goal_change),
                    ..Default::default()
                },
                now,
            )
            .unwrap();

        // Advance step 1 to done.
        now += 100;
        let step1_id = actor.goals().plan(&plan1_id).unwrap().items[0]
            .item_id
            .clone();
        let step_change = actor
            .goals()
            .step(&step1_id, Some(0), "completed", Some("done"), now)
            .unwrap();
        actor
            .keep(
                &Kept {
                    goal: Some(&step_change),
                    ..Default::default()
                },
                now,
            )
            .unwrap();

        // Write 2 versions of a goal document.
        for doc_rev in 0..2_i64 {
            now += 100;
            let rev = actor.goals().plan(&plan1_id).unwrap().revision;
            let doc_change = {
                let mut world = World {
                    now_ms: now,
                    native_session: "native-1",
                    queue_revision: 0,
                    token_hex: &mut next_hex,
                    has_job: &|_, _| false,
                };
                actor
                    .goals()
                    .act(
                        &plan1_id,
                        rev,
                        "document",
                        &json!({
                            "name": "design-notes",
                            "format": "markdown",
                            "content": format!("Document revision {doc_rev}: {}", "body ".repeat(400)),
                            "reason": format!("rev {doc_rev}"),
                            "document_revision": doc_rev
                        }),
                        &mut world,
                    )
                    .unwrap()
            };
            actor
                .keep(
                    &Kept {
                        goal: Some(&doc_change),
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        // Write 215 large checkpoints so history overflows 200 entries and log.db bloats.
        for i in 0..215_i64 {
            now += 100;
            let rev = actor.goals().plan(&plan1_id).unwrap().revision;
            let ckpt_change = {
                let mut world = World {
                    now_ms: now,
                    native_session: "native-1",
                    queue_revision: 0,
                    token_hex: &mut next_hex,
                    has_job: &|_, _| false,
                };
                actor
                    .goals()
                    .act(
                        &plan1_id,
                        rev,
                        "checkpoint",
                        &json!({
                            "progress": format!("Checkpoint {i}: {}", "detail-".repeat(80)),
                            "next_work": format!("Next step after {i}"),
                            "evidence": if i == 10 {
                                json!({"criterion-1": "verified in unit test"})
                            } else {
                                json!(null)
                            }
                        }),
                        &mut world,
                    )
                    .unwrap()
            };
            actor
                .keep(
                    &Kept {
                        goal: Some(&ckpt_change),
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        // Write an artifact revised 40 times so superseded kind=500 rows exist.
        let maker = Maker {
            agent_id: "a1",
            session: "compactor",
            persona: "Compactor",
        };
        let mut art_id = String::new();
        for i in 0..40_i64 {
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
            let made: Artifact = if i == 0 {
                let made = actor
                    .artifacts()
                    .create(
                        maker,
                        &NewArt {
                            kind: "document".into(),
                            title: "Report".into(),
                            summary: "v0".into(),
                            status: "ready".into(),
                            payload: Some(json!({"content": "v0"})),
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
                existing
            };
            actor
                .keep(
                    &Kept {
                        artifacts: &[made],
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        // Plan 2: plain non-goal plan ending AT log.last_seq() (exercises the noop_tail path!).
        let plan2_change = {
            let mut world = World {
                now_ms: now + 50,
                native_session: "native-1",
                queue_revision: 0,
                token_hex: &mut next_hex,
                has_job: &|_, _| false,
            };
            actor
                .goals()
                .create(
                    owner,
                    "steps-only",
                    "Plain Step Plan",
                    &json!([{"title": "Only Step"}]),
                    None,
                    &mut world,
                )
                .unwrap()
        };
        let plan2_id = plan2_change.plan.plan_id.clone();
        now += 50;
        actor
            .keep(
                &Kept {
                    goal: Some(&plan2_change),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        let p2_step_id = actor.goals().plan(&plan2_id).unwrap().items[0]
            .item_id
            .clone();
        for status in ["in_progress", "pending", "in_progress"] {
            now += 50;
            let step_c = actor
                .goals()
                .step(&p2_step_id, None, status, None, now)
                .unwrap();
            actor
                .keep(
                    &Kept {
                        goal: Some(&step_c),
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        // Capture full pre-compaction state.
        let last_seq_before = actor.last_seq();
        let goals_before = actor.goals().clone();
        let goal_snapshot_before = goals_before.to_snapshot();
        let artifacts_before = actor.artifacts().clone();
        let doc_v1_before = goals_before
            .read(&plan1_id, "design-notes", Some(1))
            .unwrap();
        let doc_latest_before = goals_before.read(&plan1_id, "design-notes", None).unwrap();
        let ledger_before = actor.goal_events(&plan1_id, 0, 500).unwrap();
        let next_event_before = actor.next_goal_event_id().unwrap();
        assert!(
            goals_before
                .plan(&plan1_id)
                .unwrap()
                .goal
                .as_ref()
                .unwrap()
                .history_offset
                > 0,
            "test must cover history_offset > 0"
        );
        drop(actor);

        // Run compaction off-locks with writer closed.
        let report = compact_log(
            &profile.dir,
            &codecs,
            CompactLogSpec {
                expected_last_seq: last_seq_before,
                superseded_kinds: SUPERSEDED_KEYED_KINDS,
                consolidated_kind: Some(CONSOLIDATED_GOAL_KIND),
            },
            |key, touches_max| {
                build_goal_compaction_bodies(&goal_snapshot_before, key, touches_max)
                    .map(|opt| {
                        opt.map(|bodies| ConsolidatedKeyPayload {
                            consolidated_body: bodies.consolidated,
                            noop_tail_body: bodies.noop_tail,
                        })
                    })
                    .map_err(|e| LogError::Storage(e.to_string()))
            },
        )
        .unwrap();
        assert!(report.superseded_removed > 400);
        assert!(report.consolidated_removed > 215);

        // 1. Verify `compact_log` preserved `MAX(seq)` strictly and reverse replay
        //    (`Actor::open` / `GoalReplay`) is 100% identical.
        let log = engine.open(&profile.dir, codecs.clone()).unwrap();
        assert_eq!(
            log.last_seq().unwrap(),
            last_seq_before,
            "compact_log must not change log MAX(seq)"
        );
        let (reopened, _) = Actor::open(profile.clone(), backend, log, now + 1_000).unwrap();
        // `open_goal_ledger` appends a one-time `ledger/installed` marker on the first reopen
        // after a brand-new agent creates its first goal.
        assert!(reopened.last_seq() >= last_seq_before);
        assert_eq!(reopened.goals(), &goals_before);
        assert_eq!(reopened.artifacts(), &artifacts_before);
        assert_eq!(
            reopened
                .goals()
                .read(&plan1_id, "design-notes", Some(1))
                .unwrap(),
            doc_v1_before
        );
        assert_eq!(
            reopened
                .goals()
                .read(&plan1_id, "design-notes", None)
                .unwrap(),
            doc_latest_before
        );
        assert_eq!(
            reopened.goal_events(&plan1_id, 0, 500).unwrap(),
            ledger_before
        );
        assert_eq!(reopened.next_goal_event_id().unwrap(), next_event_before);
        drop(reopened);

        // 2. Verify forward replay (GoalBook::apply, as used by goal_ledger::retire and older
        //    builds) ALSO reconstructs the 100% identical GoalBook and ArtifactBook.
        let disk = engine.open(&profile.dir, codecs).unwrap();
        let mut forward_goals = GoalBook::new();
        for item in disk.read_after(0, Kinds::only(kind::GOAL), 1_000).unwrap() {
            let record: GoalRecord = serde_json::from_slice(&item.body).unwrap();
            forward_goals.apply(&record);
        }
        assert_eq!(forward_goals, goals_before);

        let mut forward_artifacts = ArtifactBook::new();
        for item in disk
            .read_after(0, Kinds::only(kind::ARTIFACT), 1_000)
            .unwrap()
        {
            let record: clarp_kernel::artifacts::ArtifactRecord =
                serde_json::from_slice(&item.body).unwrap();
            forward_artifacts.apply(&record);
        }
        assert_eq!(forward_artifacts, artifacts_before);
    }
}
