//! What is left of a tool's account, as the tool itself said it: read, kept and shown.
//!
//! Codex writes how much of each window of its account is used, and when the window begins
//! anew, into its conversation's rollout with every count of tokens. When a turn of Codex
//! ends, the newest such record of the turn's rollout is read here
//! (`clarp_backend::limits`), kept for the tool (`clarp_kernel::quota`), and what follows
//! from it is told to the apps: a warning at four fifths of the five-hour window, a hard
//! limit, and when either is over. An app's usage screen is shown what is kept
//! (`GET /backend-usage`). The optional collectors also write their observations here.
//!
//! An agent's row says of its tool that its account is used up (`backend_quota`) while a
//! window that was said to be all used is fresh and no turn of the tool completed since:
//! advice for whoever is about to write to the agent, and no refusal. Before that, it says
//! that the account is near a limit (`state: near`, `clarp_kernel::quota_near`). Either is
//! said only where no other seat of the tool's pool would take the agent's turn ([`Rows`]).
//!
//! A turn that fails for a usage limit is a limit too, of which nothing more is known: it is
//! told as a hard limit and stands until a turn of the tool completes.
//!
//! Claude Code says of its account as it runs: with its answers it prints how much of the
//! five hours and of the week is used and when each begins anew. The newest it said in a turn
//! comes with the turn's end, is read (`clarp_backend::limits::claude`), and is kept as the
//! one word there is of that account (`clarp_kernel::standing`), shown and counted as used
//! up by the Python Host's rule for Claude. Whose account it is, is what Claude Code's own
//! files say of who is logged in, kept as a keyed digest like a login of Codex.
//!
//! Whose account a record is of is told by the login the tool is on when the record is
//! read. The file the tool keeps its login in is read for the account and the token, and of
//! both only a keyed digest is kept (the key is this Host's own, drawn once), so that
//! neither can be read back or looked for in what the Host keeps. A record that was
//! written before the login file was last written is of nobody this Host can name, and is
//! not kept.


use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Duration;

use clarp_kernel::quota::{self, Kept, Login, Tool};
use clarp_kernel::standing::Standing;
use serde_json::{Value, json};

use crate::fleet::FleetHandle;
use crate::hub::Hub;

mod desk;
mod rollout;
mod rows;
#[cfg(test)]
mod tests;

use rollout::Known;
pub(crate) use rows::{pool_cancels, verdicts};
pub use rows::{Rows, look_again, rows, watch};

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] =
    &[crate::kept::Kind::book(KIND, crate::kept::Key::Plain, fits)];

/// Whether bytes are one of this desk's records, as it reads them. One table holds five shapes,
/// told apart by their keys, which a judge does not see: a tool's standing (`Kept`), Claude's
/// (`Standing`), and the rest as text (a failure's count, Antigravity's view, the key it draws,
/// which is no JSON). So no record that is text is set aside.
fn fits(kept: &[u8]) -> bool {
    crate::kept::fits::<Kept>(kept)
        || crate::kept::fits::<Standing>(kept)
        || crate::kept::text(kept)
}

/// The kind of thing this is, among what is left with the fleet: a tool's records under the
/// tool's name, and the key that logins are named with under [`KEY`].
const KIND: &str = "quota";
const KEY: &str = "key";
/// How much of a rollout's end is read for its newest record of limits. One is written with
/// every count of tokens: the newest lay within eight thousand bytes of the end in each of
/// 37 conversations of the machine this was written on.
const TAIL: u64 = 1024 * 1024;
/// What is said of where a record was seen.
pub const SEEN_IN: &str = "rollout/token_count";
/// How often at most the seats are read for a tool whose reading is old, where its rows ask
/// whether another seat would take a turn.
const READ_ASKED_EVERY_MS: i64 = 60_000;
/// How often it is looked whether an account is still used up.
const LOOKED_EVERY: Duration = Duration::from_secs(300);
/// The tool whose records are read.
pub const CODEX: &str = "codex";
/// The tool that says of its account as it runs, and what is said of where its word is from.
pub const CLAUDE: &str = "claude";
pub const SAID_BY_CLAUDE: &str = "claude-code/rate_limit_event";

/// What a record is kept and told with.
#[derive(Clone, Copy)]
pub struct With<'a> {
    pub fleet: &'a FleetHandle,
    pub hub: &'a Hub,
    /// Which Host this is.
    pub server_id: &'a str,
    /// The home of whoever runs this Host: where the tools keep what is theirs.
    pub home: &'a Path,
    pub now_ms: i64,
}

// A broken actor's activity is unknown, so leave automatic refresh eligible.
fn agy_in_use(directory: &crate::fleet::Directory, now: i64) -> bool {
    directory
        .members
        .iter()
        .chain(&directory.janitors)
        // Antigravity over ACP is the same program and account (unless bound to its own profile).
        .filter(|member| {
            !member.record.bound() && matches!(member.record.backend.as_str(), "agy" | "agy-acp")
        })
        .any(|member| {
            let view = member.agent.view();
            view.broken.is_some()
                || clarp_kernel::usage_ask::agy_recent_activity(view.latest_turn_activity, now)
        })
}

impl<'a> With<'a> {
    /// With what an app's request has, where the user's home is, and now.
    pub fn of(app: &'a crate::edge::App, home: &'a Path) -> Self {
        Self {
            fleet: &app.fleet,
            hub: &app.hub,
            server_id: &app.server_id,
            home,
            now_ms: app.clock.now_ms(),
        }
    }
}

/// How a turn ended, as far as it says something of its tool's account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// It completed, then: the account served it.
    Completed(i64),
    /// It failed for a usage limit: the account did not serve it.
    Refused,
    /// Cut off, stopped, or failed for something else: it says nothing of the account.
    Otherwise,
}

/// Which tools' accounts are used up, by the tool's name, with what an agent's row says of
/// its tool then (`backend_quota`). A tool that is not named is not known to be.
pub type UsedUp = BTreeMap<String, Value>;

/// What the tools said of their accounts.
#[derive(Default)]
pub struct Desk {
    pub(crate) opencode_usage: crate::usage::opencode::Desk,
    /// What is kept: read from the fleet once, and written back with every change. One at a
    /// time reads and changes it.
    known: tokio::sync::Mutex<Known>,
    refresh: tokio::sync::Mutex<()>,
    verified: std::sync::Mutex<BTreeMap<String, Verification>>,
    agy_attempt: std::sync::Mutex<Option<i64>>,
    /// Which accounts were used up and which near a limit when that was last looked at, and
    /// which tools were looked at at all: to tell when it is no longer as it was.
    last: std::sync::Mutex<Option<(Looked, Vec<String>)>>,
    /// When the first window that an agent's row names begins anew: it is looked at again
    /// then, so that what it said clears as it does. The watch is woken where it moves sooner.
    wake: std::sync::Mutex<Option<i64>>,
    /// When the first seat of a pool that a used-up row waits on regains room ([`look_again`]):
    /// looked at again then too, apart from the windows the tools named, which do not move it.
    pool_wake: std::sync::Mutex<Option<i64>>,
    /// The moment a seat regained room that the seats were last read again for: once for each,
    /// since a reading that still does not show it would otherwise ask for another at once.
    read_for: std::sync::Mutex<Option<i64>>,
    /// When the seats were last read because a tool's reading was old where a row asked whether
    /// another seat would take its turn ([`ask_reading`]), and how many such reads in a row left
    /// it old: one read for every tool, once a minute at most, and less often while they fail.
    read_asked: std::sync::Mutex<(Option<i64>, u32)>,
    woken: tokio::sync::Notify,
    /// Whether another seat would take the turns of a tool that is near a limit or used up, by
    /// the tool and the model an agent runs on it, as the apps were last told it
    /// ([`look_again`]): the word, and for a used-up account when the pool regains room.
    failover: std::sync::Mutex<Told>,
    /// Whether another seat of each tool's pool would take a turn on the tool's default model
    /// from an account that is used up, as last judged ([`look_again`]): what a hard limit of
    /// the tool is told with ([`Desk::pooled`]).
    pooled: std::sync::Mutex<BTreeMap<String, Pooled>>,
    /// A hard limit of each tool that was not told because the pool took the turn: told once the
    /// pool can no longer take it ([`judge_pools`]), as the tool tells no limit twice; let go
    /// when its limit is over.
    held: std::sync::Mutex<BTreeMap<String, Held>>,
    /// Deduplicates background stale-while-revalidate quota refreshes triggered by `/backend-usage`.
    refresh_in_flight: AtomicBool,
    /// Monotonic counter bumped whenever provider quota observations change, used by the snapshot cache.
    version: AtomicU64,
}

/// Whether another seat of a tool's pool would take a turn from its used-up account, the
/// soonest moment a seat regains room where none would, and until when that holds: until the
/// reading of the seats it was judged by grows old, and five minutes at most, after which it
/// is judged again ([`watch`]).
#[derive(Debug, Clone)]
struct Pooled {
    /// From a used-up account (`quota_near::used_up_failover`): what a hard limit is told by.
    failover: clarp_kernel::quota_near::Failover,
    /// From an account near a limit (`quota_near::failover`, the rule of the near rows): what a
    /// warning is told by.
    near: clarp_kernel::quota_near::Failover,
    regains: Option<i64>,
    until_ms: i64,
    /// The seat the tool was on when it was judged (`quota_near::seat_in_use`): a hard limit
    /// held then is of that seat.
    seat: Option<String>,
}

/// A hard limit of a tool that was not told because the pool would take the turn, and the seat
/// it is of: the one the tool was on when it was held.
#[derive(Debug, Clone)]
struct Held {
    event: Value,
    seat: Option<String>,
}

/// What the apps were told of whether another seat would take the turns of a tool, by the tool
/// and the model an agent runs on it: the word, and for a used-up account the minute the pool
/// regains room.
type Told = BTreeMap<(String, String), (&'static str, Option<i64>)>;

/// Which accounts are used up, and which are near a limit and not used up, by the tool's
/// name, with what an agent's row says of its tool then.
#[derive(Clone, Default, PartialEq)]
pub struct Looked {
    pub used_up: Arc<UsedUp>,
    pub near: Arc<UsedUp>,
    pub meter: Arc<UsedUp>,
}

/// What a tool's account is as an agent's row says it: used up, near a limit, and all known
/// per-window percentages for the composer meter (issue 869).
type Said = (Option<Value>, Option<Value>, Option<Value>);

/// What is used of the window that a used-up account's row names, set on the row (no more
/// than all of it), and when it begins anew written as the row's other moments are (UTC, to
/// the second), whatever form the tool gave it in.
fn with_used(mut used_up: Option<Value>, used: impl FnOnce(&str) -> Option<f64>) -> Option<Value> {
    if let Some(said) = &mut used_up {
        let window = said["window"].as_str().unwrap_or("").to_string();
        let used = used(&window).map(|used| used.clamp(0.0, 100.0));
        said["used_percentage"] = json!(used);
        let resets_at = said["resets_at"].as_str().and_then(quota::from_text);
        said["resets_at"] = json!(resets_at.map(quota::moment));
    }
    used_up
}

fn codex_said(kept: &Kept, tool: Tool<'_>, login: Option<Login<'_>>, now_ms: i64) -> Said {
    let used_up = kept.used_up(tool, login, now_ms);
    let used_up = with_used(used_up, |window| kept.used_of(login, now_ms, window));
    let near = match &used_up {
        None => kept.near(tool, login, now_ms),
        Some(_) => None,
    };
    let meter = kept.windows_meter(tool, login, now_ms);
    (used_up, near, meter)
}

fn claude_said(kept: &Standing, tool: Tool<'_>, active: Option<&str>, now_ms: i64) -> Said {
    let used_up = kept.used_up(tool, active, now_ms);
    let used_up = with_used(used_up, |window| kept.used_of(window));
    let near = match &used_up {
        None => kept.near(tool, active, now_ms),
        Some(_) => None,
    };
    let meter = kept.windows_meter(tool, active, now_ms);
    (used_up, near, meter)
}

const VERIFICATION_MS: i64 = 60_000;

#[derive(Clone)]
pub(crate) struct LoginAccount {
    pub account: String,
    pub method: &'static str,
}

#[derive(Clone)]
enum LoginProof {
    Failed,
    Verified,
    Described(LoginAccount),
}

struct Verification {
    stamp: [u8; 32],
    at: i64,
    proof: LoginProof,
}

impl Verification {
    fn is_current(&self, stamp: [u8; 32], now: i64) -> bool {
        self.stamp == stamp && (0..VERIFICATION_MS).contains(&(now - self.at))
    }
}
