//! Whether an agent can answer now, and when it will if it cannot (feature
//! `agent_availability`, issue 918).
//!
//! Every agent row carries `availability {state, text, since_ms, back_at_ms, queue_ahead,
//! last_alive_ms}`: one calm line an app shows under the agent, with the reason and the
//! expected wait. The states, in their order of precedence:
//!
//! - `usage_limit`: no account can take the agent's turn now. A turn that waits for an account
//!   while no other seat would take it, a launch held by the account pool, or an idle agent
//!   whose tool's account is used up with no seat to move to (`backend_quota` is `exhausted`).
//! - `switching_account`: a turn waits for an account while the Host moves its tool to another
//!   one: after a usage limit, or after a sign-in that ran out.
//! - `restarting`: its process is starting again after an attempt failed, including a wait before
//!   another attempt or reopening after a Host restart.
//! - `unresponsive`: a turn runs and nothing came of it for
//!   [`UNRESPONSIVE_AFTER_MS`].
//! - `busy`: a message of the owner's said now could neither be read into the running turn nor
//!   take its place, and waits for it ([`Why`]); `queue_ahead` others run before it.
//! - `ok`: it can answer now. That includes a turn at work that the owner's send, as his apps
//!   make it with the `while_busy` setting, is read into or takes the place of
//!   (`Worker::owner_waits`): ordinary work is the chat's preview and activity to show, not a
//!   reason the agent cannot answer (Peter via Hazel, 26 Nov 2026).
//!
//! `queue_ahead` counts what runs before a message of the owner's said now
//! (`Agent::ahead_of_owner`): his own earlier words, a front desk's relay of them, a card he
//! answered, never another agent's message or automation, which wait behind his word. It is 0
//! in `ok`, where nothing keeps him waiting.
//!
//! All of it is decided from what the Host already holds ([`decide`]); nothing is asked of the
//! agent. The snapshot's row and the live event are made by the same function, so a patched
//! row equals a fresh read. The live event (`agent-roster` of kind `availability`) is sent by
//! one Host-wide task ([`run`]) when what an app shows changes (state, text, back time, queue),
//! never for a sign of life alone: an agent whose status or queue moved is looked at at once,
//! and one sweep every [`SWEEP_EVERY`] finds the turns that fell silent and the accounts that
//! changed.
//!
//! Just before the Host stops (SIGTERM: an update or an install), every event stream is sent
//! one `{type: "host-updating", text, since_ms, back_at_ms}` as its last frame
//! ([`host_updating`]). The back time is the Host's own last measured restart, else
//! [`RESTART_DEFAULT_MS`]. A snapshot never says the Host is updating: when it answers, it is up.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use clarp_actor::Status;
use clarp_kernel::failures;
use clarp_kernel::turn::{Outcome, Wait};
use clarp_kernel::while_busy::WhileBusy;
use serde::Serialize;
use serde_json::{Value, json};

use crate::fleet::Member;

/// A turn that ran this long with nothing coming of it is not responding.
pub const UNRESPONSIVE_AFTER_MS: i64 = 180_000;
/// How often the Host looks at every agent for what time alone changes while active work or
/// quota limits exist.
pub const SWEEP_EVERY: Duration = Duration::from_secs(15);
/// Sleep ceiling when every agent is idle with no upcoming clock-driven availability transition
/// and no active quota warning/exhaustion. Wakes immediately on [`Hub::availability_wait`],
/// quota changes, or relevant hub events.
const IDLE_SWEEP_CAP: Duration = Duration::from_secs(300);
/// How long a turn refused for a usage limit shows the switch to another seat, which takes the
/// next turn: by then the Host has moved the tool.
pub(crate) const SWITCH_SHOWN_MS: i64 = 120_000;
/// How long a turn refused for a usage limit with no reset known shows the limit: a usage window
/// is five hours at most, and the next turn tells again.
pub(crate) const REFUSAL_SHOWN_MS: i64 = 5 * 3_600_000;
/// How long the moves of agents are gathered before they are looked at.
const BATCHED_FOR: Duration = Duration::from_millis(100);
/// How long a tool's process takes to start, until the Host has measured a few of its own.
pub const START_DEFAULT_MS: i64 = 20_000;
/// How long the Host takes to come back after it is told to stop, until it has measured it.
pub const RESTART_DEFAULT_MS: i64 = 45_000;
/// The starts of a tool kept to estimate the next, and how many it takes to trust them.
const STARTS_KEPT: usize = 9;
const STARTS_TRUSTED: usize = 3;
/// A Host that was stopped for longer than this was stopped, not restarted: not measured.
const RESTART_MEASURED_UP_TO_MS: i64 = 15 * 60_000;
const STOPPED_AT: &str = "host-stopped-at-ms";
const RESTART_TOOK: &str = "host-restart-ms";

/// What an app shows of an agent's availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Availability {
    pub state: &'static str,
    pub text: String,
    pub since_ms: i64,
    pub back_at_ms: Option<i64>,
    pub queue_ahead: usize,
    pub last_alive_ms: Option<i64>,
}

impl Availability {
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "text": self.text,
            "since_ms": self.since_ms,
            "back_at_ms": self.back_at_ms,
            "queue_ahead": self.queue_ahead,
            "last_alive_ms": self.last_alive_ms,
        })
    }

    /// What a live event is sent for when it changes: not the times that only follow along.
    fn shown(&self) -> (&'static str, &str, Option<i64>, usize) {
        (self.state, &self.text, self.back_at_ms, self.queue_ahead)
    }
}

/// What a message of the owner's said now waits for, where it can neither be read into the
/// running turn nor take its place (`Worker::owner_waits`, the same terms as the send's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The tool compacts its conversation: a compaction is never cut.
    Compacting,
    /// The agent moves to another backend: its summary for the move runs, or the move holds
    /// the queue.
    Moving,
    /// A Codex native goal's own turn: the owner's goal at work, which a cut would pause.
    Goal,
}

impl Why {
    /// What waits for a running turn that cannot be cut, by who started it; `None` for a turn
    /// this does not know to name, which is then not guessed at.
    pub fn uncut(origin: &clarp_kernel::turn::Origin) -> Option<Self> {
        use clarp_kernel::turn::{COMPACTION, Origin, TRANSIT_SUMMARY};
        match origin {
            Origin::Trigger { name } if name == COMPACTION => Some(Self::Compacting),
            Origin::Trigger { name } if name == TRANSIT_SUMMARY => Some(Self::Moving),
            Origin::NativeGoal => Some(Self::Goal),
            _ => None,
        }
    }

    /// The Host's words for it, as the agent's activity names the same (`wire`).
    fn text(self) -> &'static str {
        match self {
            Self::Compacting => "Compacting",
            Self::Moving => "Moving to another backend",
            Self::Goal => "Working on its goal",
        }
    }
}

/// What a message of the owner's said now would wait for under each of his `while_busy`
/// settings, and how many run before it: read on the agent's thread, where the turn is, and
/// chosen by the setting where the row is made, so a change of the setting alone changes the row
/// (`Worker::owner_waits`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OwnerWaits {
    pub steer: Option<Why>,
    pub after_turn: Option<Why>,
    pub take_over: Option<Why>,
    /// The waiting messages that run before it (`Agent::ahead_of_owner`).
    pub ahead: usize,
}

impl OwnerWaits {
    /// What his message waits for under the setting the Host has now.
    pub fn under(self, setting: WhileBusy) -> Waits {
        let why = match setting {
            WhileBusy::Steer => self.steer,
            WhileBusy::AfterTurn => self.after_turn,
            WhileBusy::TakeOver => self.take_over,
        };
        Waits {
            why,
            ahead: self.ahead,
        }
    }
}

/// Whether a message of the owner's said now would wait, and how many run before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Waits {
    /// What it waits for; `None` where it is read in or takes the turn's place now.
    pub why: Option<Why>,
    /// The waiting messages that run before it (`Agent::ahead_of_owner`).
    pub ahead: usize,
}

/// What the decision reads of one agent, all of it held by the Host already.
pub struct Facts<'a> {
    pub status: &'a Status,
    /// What keeps a message of the owner's said now waiting, under the Host's setting.
    pub owner_waits: Waits,
    /// Why the agent's thread cannot answer at all now (`agent::View::broken`).
    pub broken: Option<&'a str>,
    /// The row's `backend_quota`: what it says of the tool's account.
    pub backend_quota: &'a Value,
    /// The agent runs on a provider of its own, never on the machine's accounts.
    pub bound: bool,
    /// Another seat of its tool has room and this Host moves the tool to it (the Hotseat's
    /// failover, `quota::Rows::spare_seat`).
    pub spare_seat: bool,
    /// The running turn's last sign of life: its tool's last output, else its start.
    pub last_alive_ms: Option<i64>,
    /// How long its tool takes to start ([`start_estimate`]).
    pub start_ms: i64,
    pub created_at_ms: i64,
    /// When this run of the Host started.
    pub host_started_ms: i64,
    pub now_ms: i64,
}

/// Whether the agent can answer now, and if not why and until when.
pub fn decide(facts: &Facts<'_>) -> Availability {
    let status = facts.status;
    let queue_ahead = facts.owner_waits.ahead;
    let live = status.live.as_ref();
    let at = |state: &'static str, text: String, since_ms: i64, back_at_ms: Option<i64>| {
        at_state(state, text, since_ms, back_at_ms, queue_ahead)
    };
    // The account in use is used up and no other seat would take the turn.
    let used_up = (!facts.bound)
        .then_some(facts.backend_quota)
        .filter(|row| row["state"] == "exhausted");
    let when = |field: &str| {
        used_up
            .and_then(|row| row[field].as_str())
            .and_then(clarp_kernel::quota::from_text)
    };
    if let Some(live) = live {
        let parked = live.parked.as_ref();
        if let Some(parked) = parked.filter(|parked| parked.wait.is_for_an_account()) {
            let since = parked.since_ms;
            let sign_in = parked.kind == failures::AUTH;
            let resets = parked.wait.resets_at_ms();
            // A wait that names a reset is one no other seat would take (the pool's word,
            // `Pooled::shown_reset`); one that names none waits while the Host switches.
            if !sign_in && (used_up.is_some() || resets.is_some()) {
                let back = resets.or_else(|| when("resets_at"));
                return at("usage_limit", "Usage limit".into(), since, back);
            }
            let why = if sign_in { "sign-in" } else { "usage limit" };
            return at(
                "switching_account",
                format!("Switching account ({why})"),
                since,
                None,
            );
        }
        if live.held_for_an_account {
            // The pool is holding the launch. The turn has no failed attempt to explain
            // the hold, and even a missing reset says nothing about a switch.
            let (text, back) = if used_up.is_some() {
                (
                    "Usage limit",
                    when("resets_at").filter(|at| *at > facts.now_ms),
                )
            } else {
                ("Waiting for account", None)
            };
            return at("usage_limit", text.into(), live.moved_at_ms, back);
        }
    } else {
        // Its last turn was refused for a usage limit, whatever its tool: it ended failed with
        // that kind, as a tool the Host keeps no pool of ends it.
        let refused_at = status.last.as_ref().and_then(|last| match &last.outcome {
            Outcome::Failed { reason, kind } => {
                let kind = if kind.is_empty() {
                    failures::classify_error(reason)
                } else {
                    kind
                };
                (kind == failures::USAGE_LIMIT).then_some(last.ended_at_ms)
            }
            _ => None,
        });
        let back = when("resets_at").filter(|at| *at > facts.now_ms);
        let age = |at: i64| facts.now_ms.saturating_sub(at);
        match refused_at {
            // Another seat takes the next turn: the Host is moving the tool to it.
            Some(refused) if facts.spare_seat && !facts.bound => {
                if age(refused) < SWITCH_SHOWN_MS {
                    let text = "Switching account (usage limit)".to_string();
                    return at("switching_account", text, refused, None);
                }
            }
            Some(refused) if used_up.is_some() || age(refused) < REFUSAL_SHOWN_MS => {
                return at("usage_limit", "Usage limit".into(), refused, back);
            }
            _ if used_up.is_some() => {
                let since = when("observed_at").unwrap_or_else(|| rested_since(facts));
                return at("usage_limit", "Usage limit".into(), since, back);
            }
            _ => {}
        }
    }
    // An agent being opened is starting again after the Host started; one being made now is
    // not: it is opened in a moment and can answer.
    let made_now =
        facts.broken == Some(crate::agent::OPENING) && facts.created_at_ms >= facts.host_started_ms;
    if facts.broken.is_some() && !made_now {
        return at(
            "restarting",
            "Restarting".into(),
            facts.host_started_ms,
            None,
        );
    }
    let Some(live) = live else {
        if let Some(why) = facts.owner_waits.why {
            // A move holds the queue while nothing runs.
            return at(
                "busy",
                waits_text(why, queue_ahead),
                rested_since(facts),
                None,
            );
        }
        return at_state("ok", String::new(), rested_since(facts), None, 0);
    };
    if let Some(parked) = &live.parked {
        let back = match parked.wait {
            Wait::Retry { until_ms, .. } => Some(until_ms.saturating_add(facts.start_ms)),
            Wait::Network { .. } | Wait::Account { .. } => None,
        };
        return at("restarting", "Restarting".into(), parked.since_ms, back);
    }
    // A process started again after an attempt failed. A turn's first start is ordinary work:
    // its own message waits for nothing else, and the owner's word cuts or steers past another's.
    if live.starting && !live.stopping && live.failed_attempts > 0 {
        let back = live.moved_at_ms.saturating_add(facts.start_ms);
        return at(
            "restarting",
            "Restarting".into(),
            live.moved_at_ms,
            Some(back),
        );
    }
    let alive = facts.last_alive_ms;
    if let Some(alive) = alive.filter(|_| !live.stopping)
        && facts.now_ms.saturating_sub(alive) >= UNRESPONSIVE_AFTER_MS
    {
        let mut shown = at(
            "unresponsive",
            "Not responding".into(),
            alive.saturating_add(UNRESPONSIVE_AFTER_MS),
            None,
        );
        shown.last_alive_ms = Some(alive);
        return shown;
    }
    // A turn at work that the owner's send is read into or takes the place of keeps nobody
    // waiting: its preview and activity say what it does.
    let Some(why) = facts.owner_waits.why else {
        return at_state("ok", String::new(), live.started_at_ms, None, 0);
    };
    let mut shown = at(
        "busy",
        waits_text(why, queue_ahead),
        live.started_at_ms,
        None,
    );
    shown.last_alive_ms = alive;
    shown
}

/// What the owner's message waits for, and how many run before it where any do.
fn waits_text(why: Why, ahead: usize) -> String {
    match ahead {
        0 => why.text().to_string(),
        1 => format!("{} · 1 message ahead of you", why.text()),
        many => format!("{} · {many} messages ahead of you", why.text()),
    }
}

fn at_state(
    state: &'static str,
    text: String,
    since_ms: i64,
    back_at_ms: Option<i64>,
    queue_ahead: usize,
) -> Availability {
    Availability {
        state,
        text,
        since_ms,
        back_at_ms,
        queue_ahead,
        last_alive_ms: None,
    }
}

/// Since when an agent with no turn has rested: its last turn's end, else its making.
fn rested_since(facts: &Facts<'_>) -> i64 {
    facts
        .status
        .last
        .as_ref()
        .map_or(facts.created_at_ms, |last| last.ended_at_ms)
}

/// The moment a row is made at, and the run of the Host it is made in.
pub struct At {
    pub now_ms: i64,
    pub host_started_ms: i64,
    quota: Arc<crate::quota::Rows>,
    /// What the owner's Send does while the agent works, as the Host has it now.
    while_busy: WhileBusy,
}

impl At {
    pub fn of(app: &crate::edge::App) -> Self {
        let directory = app.fleet.directory();
        Self {
            now_ms: app.clock.now_ms(),
            host_started_ms: app.hub.started_ms(),
            quota: app.hub.availability_quota.borrow().clone(),
            while_busy: WhileBusy::stored(directory.setting(clarp_kernel::while_busy::KEY)),
        }
    }
}

/// An agent's availability as its row has it.
pub fn of_member(member: &Member, view: &crate::agent::View, at: &At) -> Value {
    of(member, view, at).to_json()
}

/// Typed availability for direct `serde_json::to_vec` snapshot serialization without `Value` DOM.
pub(crate) fn of_member_typed(member: &Member, view: &crate::agent::View, at: &At) -> Availability {
    of(member, view, at)
}

fn of(member: &Member, view: &crate::agent::View, at: &At) -> Availability {
    let quota = &at.quota;
    let backend_quota = quota.of(view.backend, &member.record.model);
    decide(&Facts {
        status: &view.status,
        owner_waits: view.owner_waits.under(at.while_busy),
        broken: view.broken.as_deref(),
        backend_quota: &backend_quota,
        bound: member.record.bound(),
        spare_seat: quota.spare_seat(view.backend, &member.record.model),
        last_alive_ms: member.agent.last_alive_ms(),
        start_ms: start_estimate(view.backend),
        created_at_ms: member.record.created_at_ms,
        host_started_ms: at.host_started_ms,
        now_ms: at.now_ms,
    })
}

/// How long the last starts of each tool took, newest last.
static STARTS: LazyLock<Mutex<HashMap<String, VecDeque<i64>>>> = LazyLock::new(Mutex::default);

/// A turn's process of `backend` started and said its first word `took_ms` after it was begun.
pub(crate) fn started(backend: &str, took_ms: i64) {
    if !(0..=600_000).contains(&took_ms) {
        return;
    }
    let mut starts = STARTS.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = starts.entry(backend.to_owned()).or_default();
    if kept.len() >= STARTS_KEPT {
        kept.pop_front();
    }
    kept.push_back(took_ms);
}

/// How long a start of `backend`'s process takes: the median of its last starts on this Host,
/// once there are a few, else [`START_DEFAULT_MS`].
pub fn start_estimate(backend: &str) -> i64 {
    let starts = STARTS.lock().unwrap_or_else(PoisonError::into_inner);
    starts
        .get(backend)
        .filter(|kept| kept.len() >= STARTS_TRUSTED)
        .map_or(START_DEFAULT_MS, median)
}

fn median(kept: &VecDeque<i64>) -> i64 {
    let mut sorted: Vec<i64> = kept.iter().copied().collect();
    sorted.sort_unstable();
    sorted[sorted.len() / 2].max(1_000)
}

/// Read the last measured restart at startup, with the default for a fresh Host.
pub fn restart_estimate(data_dir: &Path) -> i64 {
    read_ms(&data_dir.join(RESTART_TOOK))
        .filter(|took| (1_000..=RESTART_MEASURED_UP_TO_MS).contains(took))
        .unwrap_or(RESTART_DEFAULT_MS)
}

/// The terminal frame for a planned restart, built entirely from memory.
pub fn host_updating(now_ms: i64, restart_ms: i64) -> Value {
    json!({
        "type": "host-updating",
        "text": "Host updating",
        "since_ms": now_ms,
        "back_at_ms": now_ms.saturating_add(restart_ms),
    })
}

/// Note the stop for the next start to measure. This can block on the data volume.
pub fn record_stopped(data_dir: &Path, now_ms: i64) {
    let _ = std::fs::write(data_dir.join(STOPPED_AT), now_ms.to_string());
}

/// The Host listens again: how long it was away since it was told to stop is kept, as the
/// back time of the next stop. A stop longer than a restart is not kept.
pub fn host_started(data_dir: &Path, now_ms: i64) {
    let stopped = data_dir.join(STOPPED_AT);
    let Some(at) = read_ms(&stopped) else {
        return;
    };
    let _ = std::fs::remove_file(&stopped);
    let took = now_ms.saturating_sub(at);
    if (1_000..=RESTART_MEASURED_UP_TO_MS).contains(&took) {
        let _ = std::fs::write(data_dir.join(RESTART_TOOK), took.to_string());
    }
}

fn read_ms(path: &Path) -> Option<i64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The live event of an agent's availability.
pub fn event(member: &Member, availability: Value) -> Value {
    json!({
        "type": "agent-roster",
        "kind": "availability",
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "fields": { "availability": availability },
    })
}

/// Earliest strictly future wall-clock timestamp (`ms`) at which an agent's `Availability`
/// row can change solely due to time passing. Past timestamps are ignored so already-elapsed
/// estimates (such as a slow restart) do not cause tight resweep loops.
fn next_future_transition_ms(
    row: &Availability,
    busy: bool,
    last_alive_ms: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    let mut consider = |at: i64| {
        if at > now_ms {
            earliest = Some(match earliest {
                Some(prev) => prev.min(at),
                None => at,
            });
        }
    };
    if let Some(back) = row.back_at_ms {
        consider(back);
    }
    match row.state {
        "switching_account" => {
            consider(row.since_ms.saturating_add(SWITCH_SHOWN_MS));
        }
        "usage_limit" => {
            consider(row.since_ms.saturating_add(REFUSAL_SHOWN_MS));
        }
        _ => {}
    }
    if busy && row.state != "unresponsive" {
        let alive = last_alive_ms.unwrap_or(row.since_ms);
        consider(alive.saturating_add(UNRESPONSIVE_AFTER_MS));
    }
    earliest
}

/// Computes the next sweep sleep duration from tracked per-agent clock deadlines, sleeping up to
/// [`IDLE_SWEEP_CAP`] when no agent has a future time-driven availability transition.
fn next_sweep_wait(deadlines: &HashMap<String, i64>, now_ms: i64) -> Duration {
    let soonest = deadlines.values().copied().filter(|at| *at > now_ms).min();
    match soonest {
        Some(at) => {
            let rem_ms = u64::try_from(at.saturating_sub(now_ms)).unwrap_or(0);
            Duration::from_millis(rem_ms).clamp(Duration::from_secs(1), IDLE_SWEEP_CAP)
        }
        None => IDLE_SWEEP_CAP,
    }
}

fn is_quota_event(json: &str) -> bool {
    json.contains("\"backend-quota\"") || json.contains("\"provider-limit\"")
}

async fn wait_quota_event(
    events: &mut tokio::sync::broadcast::Receiver<Arc<crate::hub::Published>>,
    app: &crate::edge::App,
    last_version: u64,
) {
    loop {
        match events.recv().await {
            Ok(event) => {
                if app.limits.version() != last_version || is_quota_event(&event.json) {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Tells the apps when an agent's availability changes: one task for the whole Host. It looks at
/// an agent at once when its status or queue moved (`Hub::availability_moved`), and schedules
/// time-driven sweeps from each agent's next transition deadline (capped at [`IDLE_SWEEP_CAP`]
/// when all agents are idle). The accounts are read on a task of their own, waking immediately
/// on quota changes and sleeping up to [`IDLE_SWEEP_CAP`] when no tool is near or at a limit.
pub fn run(app: &crate::edge::App) {
    let reader = app.clone();
    tokio::spawn(async move {
        let mut events = reader.hub.resume(None).live;
        loop {
            while matches!(
                events.try_recv(),
                Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
            ) {}
            let rows = crate::quota::rows(&reader).await;
            let active_quota = !rows.used_up().is_empty()
                || !rows.of(crate::quota::CLAUDE, "").is_null()
                || !rows.of(crate::quota::CODEX, "").is_null();
            reader.hub.availability_quota.send_if_modified(|previous| {
                if **previous == rows {
                    return false;
                }
                *previous = Arc::new(rows);
                true
            });
            let version = reader.limits.version();
            let wait = if active_quota {
                SWEEP_EVERY
            } else {
                IDLE_SWEEP_CAP
            };
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = wait_quota_event(&mut events, &reader, version) => {}
            }
        }
    });
    let mut accounts = app.hub.availability_quota.subscribe();
    let app = app.clone();
    tokio::spawn(async move {
        let mut told: HashMap<String, Availability> = HashMap::new();
        let mut deadlines: HashMap<String, i64> = HashMap::new();
        // How every agent stands at the start says nothing new: an app reads it in the snapshot.
        look(&app, None, &mut told, &mut deadlines, false);
        loop {
            let wait = next_sweep_wait(&deadlines, app.clock.now_ms());
            let moved = tokio::select! {
                () = tokio::time::sleep(wait) => None,
                Ok(()) = accounts.changed() => None,
                () = app.hub.availability_wait() => {
                    // What moved in the same breath is looked at together.
                    tokio::time::sleep(BATCHED_FOR).await;
                    Some(app.hub.take_availability_moved())
                }
            };
            look(&app, moved.as_ref(), &mut told, &mut deadlines, true);
        }
    });
}

/// Looks at the agents that `moved` names (every agent where it names none), and tells the
/// apps of each whose availability changed, where `tell`.
fn look(
    app: &crate::edge::App,
    moved: Option<&HashSet<String>>,
    told: &mut HashMap<String, Availability>,
    deadlines: &mut HashMap<String, i64>,
    tell: bool,
) {
    let directory = app.fleet.directory();
    let at = At::of(app);
    let mut seen = HashSet::new();
    for member in directory.members.iter().chain(&directory.janitors) {
        let id = &member.record.agent_id;
        if moved.is_some_and(|moved| !moved.contains(id)) {
            continue;
        }
        seen.insert(id.clone());
        let view = member.agent.view();
        let now = of(member, &view, &at);
        let busy = view.status.live.is_some();
        match next_future_transition_ms(&now, busy, member.agent.last_alive_ms(), at.now_ms) {
            Some(deadline) => {
                deadlines.insert(id.clone(), deadline);
            }
            None => {
                deadlines.remove(id);
            }
        }
        // An agent first seen able to answer has nothing to tell: its row says so.
        let changed = match told.get(id) {
            Some(before) => before.shown() != now.shown(),
            None => now.state != "ok",
        };
        if changed && tell {
            app.hub.publish(event(member, now.to_json()), at.now_ms);
        }
        told.insert(id.clone(), now);
    }
    if moved.is_none() {
        // An agent the Host no longer has is forgotten.
        told.retain(|id, _| seen.contains(id));
        deadlines.retain(|id, _| seen.contains(id));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
