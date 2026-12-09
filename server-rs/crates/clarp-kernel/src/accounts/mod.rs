//! The turns of one account pool, when an account is out.
//!
//! A pool is the agents of one tool on one machine: they share the tool's login. When a turn
//! fails because the account is out (its limit is reached, its sign-in failed, its plan does
//! not offer the model), the owner's selector can put another login in place. The selector is
//! a program of the owner's, and it changes the login the whole machine uses. So nothing of the
//! pool's tool may run while it does: a tool that is running refreshes its token now and then
//! and writes the old account back over the new login. Every running turn of the pool is
//! stopped first, the selector is asked once for all of them, and they are taken up again.
//!
//! This is the Python Host's coordinator (`server/lib/account_failover.py`) with the plan it
//! asks (`server/lib/policies/failover.py`), as a machine that does nothing by itself: it is
//! told what happened and answers what is to be done ([`Effect`]). Its rules were paid for
//! there, each by an incident, and are kept as they are:
//!
//! - A turn is never left waiting for ever. After half an hour it runs, fails on its account,
//!   and its user is told why ([`MAX_PARK_MS`]); it is never parked a second time. Where a
//!   turn's tool said when the account has usage again, every waiting turn of that model
//!   waits until then instead, where that is later ([`Pool::out_until`]), and may wait again
//!   for a next reset: the selector is asked less often meanwhile, within a minute of a turn
//!   that comes, and once after the first such reset. A turn let go at its reset runs on while
//!   the recovery waits for another model's later reset: only a new failure on its account
//!   takes it up again. (The Rust Host's own rule: `docs/differences.md`.)
//! - A selector that gives no answer has said nothing about the accounts: asked again later.
//! - An answer for some of the models takes up the turns of those models; the others wait
//!   while the pool works, and nothing is stopped for them. One of them that runs at its own
//!   half hour is the trial for the rest: when it has run a minute without failing on its
//!   account, the model is back and they start.
//! - A turn that meets the limit again soon after it was taken up is a relapse: the selector's
//!   answer did not hold. It is asked later each time, and the fifth relapse ends the turn
//!   ([`MAX_RELAPSES`]).
//! - A plan that does not offer a model is a fact about one turn: it stops nobody else, and
//!   after three answers without that model the turn ends with what the provider said.
//!
//! Held to the Python coordinator's own behaviour in 37 situations
//! (`tests/fixtures/account-pool-vectors.json`, written by
//! `server-rs/tools/account-pool-vectors.py`).

use std::collections::BTreeSet;

use serde_json::{Value, json};

/// How long after one asking of the selector the next is due.
pub const RECHECK_MS: i64 = 60_000;
/// How long a turn waits for an account in all, before it runs and fails where its user sees it.
pub const MAX_PARK_MS: i64 = 1_800_000;
/// A turn that fails on its account sooner than this after a recovery took it up has relapsed.
pub const QUIET_MS: i64 = 600_000;
/// The relapse in a row at which a turn that relapses ends.
pub const MAX_RELAPSES: u32 = 5;
/// How many answers without its model a turn parked for its plan hears before it ends.
pub const PLAN_CHECKS: u32 = 3;
/// The same on the Rust Host: the first answer of the selector that leaves the turn's model
/// out ends it. That is a choice of how long to wait, not proof that no account has the model
/// (an answer says only what the account it made active serves); waiting three minutes on
/// it left a turn shown as waiting for usage it did not lack (issue 720, `docs/differences.md`).
pub const PLAN_CHECKS_HERE: u32 = 1;
/// How long a recovery that a starting Host takes up waits for its turns to come back.
pub const CARRIED_WAIT_MS: i64 = 120_000;
/// How often it looks for them meanwhile.
pub const CARRIED_POLL_MS: i64 = 1_000;
/// How long a pass waits for the turns it had stopped. (The Python coordinator stops a turn
/// in place: ten seconds to end, ten more after it is killed, ten for what it left behind.)
pub const STOP_WAIT_MS: i64 = 30_000;

/// What the owner's selector said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// An account serves every model that was asked for.
    All,
    /// The account now active serves only these of them. Nothing is known of the others
    /// beyond that it does not serve them now.
    Only(BTreeSet<String>),
    /// It looked, and no account serves: wait for a limit to pass.
    NoAccount,
    /// No answer: it timed out, ended badly, or said something that cannot be read. That
    /// says nothing about the accounts.
    NoAnswer,
    /// It could not be run at all.
    Failed,
}

/// What a selector's answer is, from how it ended and what it printed (`switch_account`).
/// `exit`: its exit code, or nothing where it was ended for taking too long.
pub fn read(exit: Option<i32>, printed: &str, models: &[String]) -> Verdict {
    if exit != Some(0) {
        return Verdict::NoAnswer;
    }
    let Ok(Value::Object(said)) = serde_json::from_str::<Value>(printed) else {
        return Verdict::NoAnswer;
    };
    match said.get("available") {
        Some(Value::Bool(true)) => {
            let Some(served) = said.get("models") else {
                // A selector that does not say which: all of them.
                return Verdict::All;
            };
            let Some(served) = served.as_array() else {
                return Verdict::NoAnswer;
            };
            let mut covered = BTreeSet::new();
            for model in served {
                let Some(model) = model.as_str() else {
                    return Verdict::NoAnswer;
                };
                if models.iter().any(|asked| asked == model) {
                    covered.insert(model.to_string());
                }
            }
            if models.iter().all(|asked| covered.contains(asked)) {
                Verdict::All
            } else {
                Verdict::Only(covered)
            }
        }
        // The selector tells its own failure as `available: false` with an `error`. Only a
        // bare false is a word about the accounts.
        Some(Value::Bool(false)) if !said.get("error").is_some_and(crate::python::truthy) => {
            Verdict::NoAccount
        }
        _ => Verdict::NoAnswer,
    }
}

/// What the selector is given on its standard input: the models the waiting turns run on.
pub fn asked(models: &[String]) -> String {
    crate::python::dumps_ascii(&json!({ "models": models }))
}

// ---- the plan --------------------------------------------------------------------------------

/// One waiting turn, as the plan sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Work<'a> {
    pub model: &'a str,
    /// Its process is gone.
    pub stopped: bool,
}

/// What is known of the accounts when the plan is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checked {
    /// The selector was not asked in this pass.
    NotYet,
    Yes,
    No,
    NoAnswer,
    Failed,
}

/// What the plan says is to be done with the waiting turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// A turn of the pool still runs: stop it first.
    Kill { reason: &'static str },
    /// Ask the selector, for these models.
    Check { models: Vec<String> },
    /// Take the waiting turns up again.
    Resume { reason: &'static str },
    /// Leave them waiting, and look again after so long.
    Park { reason: &'static str, delay_ms: i64 },
    /// Let them go: nothing waits any more, or they waited as long as a turn may.
    Release { reason: &'static str },
}

pub const NO_OWNED_WORK: &str = "no-owned-work";
pub const PARK_EXPIRED: &str = "park-expired";

/// The plan of one recovery (`FailoverPlan.decide`). It reads no clock.
pub fn decide(
    work: &[Work<'_>],
    verdict: Checked,
    parked_since_ms: i64,
    next_check_ms: i64,
    checked_models: &[String],
    now_ms: i64,
) -> Decision {
    if work.is_empty() {
        return Decision::Release {
            reason: NO_OWNED_WORK,
        };
    }
    let reason = match verdict {
        Checked::NotYet => {
            if work.iter().any(|item| !item.stopped) {
                return Decision::Kill {
                    reason: "owned-work-still-running",
                };
            }
            let delay_ms = next_check_ms - now_ms;
            if delay_ms > 0 {
                return Decision::Park {
                    reason: "recheck-not-due",
                    delay_ms,
                };
            }
            let models: BTreeSet<&str> = work.iter().map(|item| item.model).collect();
            return Decision::Check {
                models: models.into_iter().map(str::to_string).collect(),
            };
        }
        Checked::Yes => {
            // A turn that arrived meanwhile can be of a model that was not asked for: it
            // waits with the rest for one more whole asking.
            let all = |item: &Work<'_>| checked_models.iter().any(|model| model == item.model);
            if work.iter().all(all) {
                return Decision::Resume {
                    reason: "account-verified",
                };
            }
            "unchecked-model"
        }
        Checked::No => "no-account",
        Checked::NoAnswer => "inconclusive",
        Checked::Failed => "recovery-failed",
    };
    if now_ms - parked_since_ms >= MAX_PARK_MS {
        return Decision::Release {
            reason: PARK_EXPIRED,
        };
    }
    Decision::Park {
        reason,
        delay_ms: RECHECK_MS,
    }
}


mod pool;
#[cfg(test)]
mod tests;

pub use pool::{Effect, Pool, Starting, Timer};
