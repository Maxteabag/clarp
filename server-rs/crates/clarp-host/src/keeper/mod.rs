//! The Goal keeper at the Host's edge: the loop that keeps the books of durable goals
//! beside the agents that do the work.
//!
//! The rules are the kernel's ([`clarp_kernel::goals::keeper`]): where a goal's next update
//! reads from, what happened since, whether the goal has stalled, the prompt, what is taken
//! from a model's answer, and which goals are due; and the goal book's own write
//! ([`clarp_kernel::goals::GoalBook::updater`]). Here is what they need of a Host, as the
//! Python Host gives it (`janitor_autonomy.goal_keeper_once`, `goal_keeper.update` and
//! `run_batch`).
//!
//! **The loop.** Every fifteen seconds, for each keeper that is on, the open goals of the
//! agents in its scope are looked at; the ones whose folded triggers are ripe, two at most,
//! are updated in one run of the janitor, side by side: each is read, asked of the
//! janitor's model once, and written through the thread of the agent that owns it, as the
//! owner's own tool writes. One run at a time. The owner is never prompted, told or
//! interrupted, and what a goal's world held is shown to a model that has nothing to act
//! with ([`crate::once::read`]).
//!
//! **A goal's world.** Conversation revisions show when a turn ended or a helper reported.
//! The model reads the goal record and structured activity, with no conversation or tool text.
//! Only active goals are updated.
//!
//! **What is kept**, with the fleet: each keeper's own state of its goals (when a fold
//! began, when a failed update is tried again, which goals were read from their start),
//! and a receipt of what was done with a goal in a run, the newest two hundred of a goal. A
//! receipt is kept after the write it tells of, in another store: a Host that dies between
//! the two has the write and no receipt of it.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clarp_actor::conversation::{Versioned, Which};
use clarp_backend::Reading;
use clarp_kernel::conversation::Entry;
use clarp_kernel::goals::Goal;
use clarp_kernel::goals::keeper::{self as rules, ROLE};
use clarp_kernel::janitors::book::Agent;
use clarp_kernel::janitors::demand::in_scope;
use clarp_kernel::python;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::agent::Unavailable;
use crate::edge::App;
use crate::fleet::{Directory, Member};
use crate::goaltool::{self, Ask, Written};
use crate::model_fallbacks::{Failure, execute};
use crate::once;
use crate::tools::ToolAnswer;
use crate::wire;

/// What this desk keeps, declared once (`kept.rs`; judged when read where it says so).
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    // One for every attachment ever looked at, listed at the first pass: judged when read.
    crate::kept::Kind::book(PROGRESS, crate::kept::Key::Plain, crate::kept::json).when_read(),
    // One for each of a goal's newest receipts, listed at the first pass: judged when read.
    crate::kept::Kind::book(RECEIPTS, crate::kept::Key::Plain, crate::kept::json).when_read(),
];

/// The kinds of thing the keeper leaves with the fleet: a keeper's own state of its goals,
/// under the attachment it is kept for, and a receipt, under its id.
const PROGRESS: &str = "keeper-progress";
const RECEIPTS: &str = "keeper-receipts";
use clarp_goals_domain::keeper::{
    HELD_STEP_DETAIL as HELD, RECEIPTS_PRUNE_CHUNK, STALLED_NEXT_WORK as STALLED_NEXT,
    project_receipt_summary, prune_receipts, receipt_order_key as order,
};
/// How long a model is given for one goal. A run is given up after three minutes.
const WITHIN: Duration = Duration::from_secs(150);
/// How many rows are asked of an agent at once.
const PAGE: usize = 200;
/// The maximum number of simultaneous model reads per keeper run.
const GOALS_AT_ONCE: i64 = 2;
/// The trigger a keeper's own state is kept under.
const TURN_ENDS: &str = "agent-work-completed";

/// Maximum sleep when no enabled Goal keeper has any active durable goals to watch.
const IDLE_CAP: Duration = Duration::from_secs(300);
/// Intervals below this threshold are explicit test cadences and preserve fixed polling.
const FAST_TEST_THRESHOLD: Duration = Duration::from_secs(5);

/// The Goal keeper of this Host: what it keeps (`None` until it was read where it is kept),
/// and what it has read of each goal's world since where the goal's update reads from.
#[derive(Default)]
pub struct Desk {
    held: tokio::sync::Mutex<Option<Kept>>,
    seen: std::sync::Mutex<HashMap<String, Seen>>,
    /// One pass at a time: a run that still asks its model is not overtaken.
    passing: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Kept {
    /// Each keeper's own state of its goals, by the attachment it is kept under.
    progress: BTreeMap<String, Value>,
    /// The receipts of each goal, the oldest first.
    receipts: BTreeMap<String, Vec<Value>>,
}

#[derive(PartialEq, Eq)]
struct LedgerKey {
    plan_revision: i64,
    event_count: i64,
    last_event_at: Option<i64>,
    requested: i64,
    head_revision: u64,
}

/// Cached ledger query for a goal so idle 15-second keeper passes do not wake dormant owner
/// agents when neither the plan's ledger counters nor the owner's log head has moved.
struct CachedLedger {
    key: LedgerKey,
    start: i64,
    events: Vec<rules::Event>,
}

/// What was read of a goal's world since the time its update reads from.
struct Seen {
    since_ms: i64,
    agents: HashMap<String, Read>,
    ledger: Option<CachedLedger>,
}

/// How far an agent's conversation was read, and what of it was written since: each row
/// once, as it last was, in the order they changed.
struct Read {
    revision: u64,
    rows: Vec<rules::Row>,
}

fn clip(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

impl Desk {
    /// What the keeper keeps, read where it is kept the first time it is asked for.
    async fn held(
        &self,
        app: &App,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Kept>>, Unavailable> {
        let mut held = self.held.lock().await;
        if held.is_none() {
            let mut kept = Kept::default();
            for (attachment, written) in app.fleet.kept_listed(PROGRESS).await? {
                if let Ok(progress) = serde_json::from_slice::<Value>(&written) {
                    kept.progress.insert(attachment, progress);
                }
            }
            for (_, written) in app.fleet.kept_listed(RECEIPTS).await? {
                let Ok(receipt) = serde_json::from_slice::<Value>(&written) else {
                    continue;
                };
                let plan_id = receipt["plan_id"].as_str().unwrap_or_default().to_string();
                kept.receipts.entry(plan_id).or_default().push(receipt);
            }
            for of_a_goal in kept.receipts.values_mut() {
                of_a_goal.sort_by_key(order);
            }
            let let_go = prune_receipts(&mut kept.receipts, app.clock.now_ms());
            *held = Some(kept);
            for chunk in let_go.chunks(RECEIPTS_PRUNE_CHUNK) {
                let deletes: Vec<(&'static str, String)> =
                    chunk.iter().map(|id| (RECEIPTS, id.clone())).collect();
                if let Err(why) = app.fleet.change_together(Vec::new(), deletes).await {
                    app.fleet.unkept(RECEIPTS, &why.0);
                    break;
                }
            }
        }
        Ok(held)
    }

    /// A keeper's own state of its goals. What cannot be read is no state.
    async fn progress(&self, app: &App, attachment: &str) -> Value {
        let Ok(held) = self.held(app).await else {
            return json!({});
        };
        let kept = held.as_ref().and_then(|kept| kept.progress.get(attachment));
        kept.cloned().unwrap_or_else(|| json!({}))
    }

    async fn keep_progress(&self, app: &App, attachment: &str, progress: Value) {
        let Ok(mut held) = self.held(app).await else {
            return;
        };
        let Some(kept) = held.as_mut() else {
            return;
        };
        if kept.progress.get(attachment) == Some(&progress) {
            return;
        }
        let written = serde_json::to_vec(&progress).unwrap_or_default();
        kept.progress.insert(attachment.to_string(), progress);
        drop(held);
        app.fleet
            .keep_said(PROGRESS, attachment.to_string(), Some(written))
            .await;
    }

    /// Keeps a receipt, enforcing per-goal, 7-day, and global rolling caps.
    async fn keep_receipt(&self, app: &App, receipt: Value) {
        let (plan_id, id) = (
            receipt["plan_id"].as_str().unwrap_or_default().to_string(),
            receipt["receipt_id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        );
        let written = serde_json::to_vec(&receipt).unwrap_or_default();
        let mut let_go = Vec::new();
        if let Ok(mut held) = self.held(app).await
            && let Some(kept) = held.as_mut()
        {
            let of_the_goal = kept.receipts.entry(plan_id).or_default();
            of_the_goal.retain(|known| known["receipt_id"] != receipt["receipt_id"]);
            of_the_goal.push(receipt);
            let_go = prune_receipts(&mut kept.receipts, app.clock.now_ms());
        }
        let rows = vec![(RECEIPTS, id, written)];
        let deletes: Vec<(&'static str, String)> =
            let_go.into_iter().map(|old| (RECEIPTS, old)).collect();
        if let Err(why) = app.fleet.change_together(rows, deletes).await {
            app.fleet.unkept(RECEIPTS, &why.0);
        }
    }

    /// What was read of a goal since this time: taken out to be read on from, and put back.
    fn take(&self, plan_id: &str, since_ms: i64) -> Seen {
        let known = self
            .seen
            .lock()
            .ok()
            .and_then(|mut seen| seen.remove(plan_id));
        match known.filter(|seen| seen.since_ms == since_ms) {
            Some(seen) => seen,
            None => Seen {
                since_ms,
                agents: HashMap::new(),
                ledger: None,
            },
        }
    }

    fn put(&self, plan_id: &str, seen: Seen) {
        if let Ok(mut all) = self.seen.lock() {
            all.insert(plan_id.to_string(), seen);
        }
    }

    /// Nothing is held of a goal that is open no more.
    fn forget_all_but(&self, open: &[String]) {
        if let Ok(mut all) = self.seen.lock() {
            all.retain(|plan_id, _| open.contains(plan_id));
        }
    }
}


// ---- what is told of the keeper ----------------------------------------------------------------

/// Says on each plan that has a goal how the Goal keeper stands to it (`plan.updater`, the
/// Python Host's `goal_keeper.public_state`): the switch and the last run of the keeper the
/// Host has of its own, this goal's last failed update and when it is tried again, and the
/// newest receipt of the goal.
pub(crate) async fn tell<'a>(app: &App, plans: impl Iterator<Item = &'a mut Value>) {
    let mut plans: Vec<_> = plans.collect();
    if app.fleet.delegation_view.any() {
        let mut cache = HashMap::new();
        for plan in &mut plans {
            let Some(owner) = plan["agent_id"].as_str() else {
                continue;
            };
            if !plan["ledger"].is_object() || !app.fleet.delegation_view.has_principal(owner) {
                continue;
            }
            if !cache.contains_key(owner) {
                let Ok(row) = app
                    .fleet
                    .goal_delegation(crate::fleet::delegations::Request::Current(owner.into()))
                    .await
                else {
                    continue;
                };
                cache.insert(owner.to_owned(), row);
            }
            let row = cache[owner].clone();
            plan["ledger"]["delegation"] = row;
        }
    }
    let own = app.janitors.read(app, |book, _, _| {
        let agent_id = clarp_kernel::janitors::own_id(ROLE)?;
        let config = book.configs.get(agent_id)?;
        let mut kept_under = book.triggers_of(agent_id).into_iter();
        let kept_under = kept_under.find(|(_, kept)| kept.enabled && kept.trigger_id == TURN_ENDS);
        let last_error = (!config.last_error.is_empty()).then(|| config.last_error.clone());
        let general = json!({
            "enabled": config.enabled, "janitor_agent_id": agent_id,
            "last_run_at": config.last_run_at, "last_error": last_error,
        });
        Some((general, kept_under.map(|(id, _)| id.clone())))
    });
    let own = own.await.ok().flatten();
    let Ok(held) = app.keeper.held(app).await else {
        return;
    };
    let Some(kept) = held.as_ref() else {
        return;
    };
    for plan in plans {
        if !plan.get("updater").is_some_and(Value::is_object) {
            continue;
        }
        let plan_id = plan["plan_id"].as_str().unwrap_or_default().to_string();
        let newest = kept.receipts.get(&plan_id).and_then(|all| all.last());
        let last_receipt = newest.map(project_receipt_summary);
        let mut told = json!({
            "enabled": false, "janitor_agent_id": null, "last_run_at": null,
            "last_error": null, "goal_error": null, "retry_at": null,
            "last_receipt": last_receipt,
        });
        if let Some((general, kept_under)) = &own {
            for key in ["enabled", "janitor_agent_id", "last_run_at", "last_error"] {
                told[key] = general[key].clone();
            }
            let progress = kept_under.as_ref().and_then(|id| kept.progress.get(id));
            if let Some(goal) = progress.map(|progress| &progress["goals"][plan_id.as_str()]) {
                if python::truthy(&goal["last_error"]) {
                    told["goal_error"] = goal["last_error"].clone();
                }
                told["retry_at"] = goal["retry_at"].clone();
            }
        }
        plan["updater"] = told;
    }
}

/// What the goal tool printed, with the keeper told on every plan in it.
pub(crate) async fn told_in(app: &App, mut said: ToolAnswer) -> ToolAnswer {
    if said.exit != 0 || !said.stdout.contains("\"updater\"") {
        return said;
    }
    let Ok(mut printed) = serde_json::from_str::<Value>(said.stdout.trim()) else {
        return said;
    };
    match &mut printed {
        Value::Array(plans) => tell(app, plans.iter_mut()).await,
        plan => tell(app, std::iter::once(plan)).await,
    }
    said.stdout = format!("{printed}\n");
    said
}

/// `clarp-goal receipts PLAN_ID [LIMIT]`: the receipts of a goal, the newest first, twenty
/// where no number is given and two hundred at most.
pub(crate) async fn receipts_said(app: &App, plan_id: &str, limit: Option<i64>) -> ToolAnswer {
    let most = usize::try_from(limit.unwrap_or(20).clamp(1, 200)).unwrap_or(1);
    let mut found = Vec::new();
    if let Ok(held) = app.keeper.held(app).await
        && let Some(of_the_goal) = held.as_ref().and_then(|kept| kept.receipts.get(plan_id))
    {
        found.extend(of_the_goal.iter().rev().take(most).cloned());
    }
    ToolAnswer::printed(0, Value::Array(found).to_string())
}

/// Puts on each run of a keeper the receipts of the goals it handled (`receipts`, as the
/// Python Host's runs have them; a run of another janitor has none).
pub(crate) async fn with_receipts(app: &App, runs: &mut [Value]) {
    let Ok(held) = app.keeper.held(app).await else {
        return;
    };
    let Some(kept) = held.as_ref() else {
        return;
    };
    for run in runs {
        let mut of_the_run: Vec<&Value> = kept
            .receipts
            .values()
            .flatten()
            .filter(|receipt| receipt["run_id"] == run["run_id"])
            .collect();
        if !of_the_run.is_empty() {
            of_the_run.sort_by_key(|receipt| order(receipt));
            run["receipts"] = json!(of_the_run);
        }
    }
}


mod run_loop;
mod world;

pub use run_loop::run;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
