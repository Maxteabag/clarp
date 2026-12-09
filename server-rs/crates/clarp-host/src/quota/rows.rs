//! Agent-row quota status (`Rows`), pool verdicts, and periodic quota watcher.

use std::collections::BTreeMap;
use std::sync::PoisonError;

use serde_json::{Value, json};

use super::{CLAUDE, CODEX, LOOKED_EVERY, Looked, Pooled, Told, UsedUp, With};

/// What the agents' rows say of their tools' accounts (`backend_quota`): used up, and else
/// near a limit, where no other seat of the tool would take the agent's turn.
#[derive(PartialEq)]
pub struct Rows {
    looked: Looked,
    accounts: clarp_kernel::recovery::Accounts,
    /// The tools whose pool has the owner's selector, which moves the tool to another seat
    /// when its account is used up.
    selectors: std::collections::BTreeSet<&'static str>,
    /// The seats as `GET /hotseat/status` serves them, where a tool is near a limit or used up.
    desk: Value,
    /// The model each tool that is near a limit or used up runs for an agent that names none.
    defaults: BTreeMap<String, String>,
}

impl Rows {
    /// For an answer that says nothing of the accounts.
    pub fn unasked() -> Self {
        Self {
            looked: Looked::default(),
            accounts: clarp_kernel::recovery::Accounts::None,
            selectors: Default::default(),
            desk: Value::Null,
            defaults: BTreeMap::new(),
        }
    }

    /// The model the tool runs for an agent: its own, else the tool's default.
    fn model<'a>(&'a self, tool: &str, model: &'a str) -> &'a str {
        if model.is_empty() {
            self.defaults.get(tool).map_or("", String::as_str)
        } else {
            model
        }
    }

    /// Whether another seat of its tool has room and this Host moves the tool to it, for an
    /// agent on `model` (`availability`: a turn refused for a usage limit is then a switch).
    pub fn spare_seat(&self, tool: &str, model: &str) -> bool {
        self.failover(tool, model) == clarp_kernel::quota_near::Failover::Spare
    }

    /// Whether another seat would take a turn of an agent on `model` from its tool.
    fn failover(&self, tool: &str, model: &str) -> clarp_kernel::quota_near::Failover {
        let selector = self.selectors.contains(tool);
        let model = self.model(tool, model);
        clarp_kernel::quota_near::failover(self.accounts, tool, model, selector, &self.desk)
    }

    /// Whether another seat would take a turn of an agent on `model` from its tool whose
    /// account is used up, and when the pool regains room where none would. A seats reading
    /// that is old or failed says nothing of now: the account in use then stands as used up,
    /// with its own reset (`failover: unknown`), rather than room being taken from it.
    fn used_up_failover(
        &self,
        tool: &str,
        model: &str,
    ) -> (clarp_kernel::quota_near::Failover, Option<i64>) {
        let selector = self.selectors.contains(tool);
        let model = self.model(tool, model);
        clarp_kernel::quota_near::used_up_failover(self.accounts, tool, model, selector, &self.desk)
    }

    /// What the row of an agent on this tool and model says of its account.
    pub fn of(&self, tool: &str, model: &str) -> Value {
        if let Some(used_up) = self.looked.used_up.get(tool) {
            let (failover, regains) = self.used_up_failover(tool, model);
            return clarp_kernel::quota_near::used_up_row(used_up, failover, regains);
        }
        let Some(near) = self.looked.near.get(tool) else {
            return Value::Null;
        };
        clarp_kernel::quota_near::row(near, self.failover(tool, model))
    }

    /// Full per-window account quota for the composer meter (even below the `near` threshold),
    /// absent where the Host has no reading for `tool` (issue 869).
    pub fn account_quota(&self, tool: &str) -> Option<Value> {
        self.looked.meter.get(tool).cloned()
    }

    /// Which tools' accounts are used up for an agent on the tool's default model: the tools
    /// whose row says so.
    pub fn used_up(&self) -> UsedUp {
        let tools = self.looked.used_up.keys();
        let rows = tools.map(|tool| (tool.clone(), self.of(tool, "")));
        rows.filter(|(_, row)| !row.is_null()).collect()
    }
}

/// What the agents' rows say of their tools' accounts now, for an app's request. The seats
/// are read as they are kept, and only where a tool is near a limit.
pub async fn rows(app: &crate::edge::App) -> Rows {
    let home = crate::config::home();
    let looked = app.limits.used_up(With::of(app, &home)).await;
    let desk = if looked.near.is_empty() && looked.used_up.is_empty() {
        Value::Null
    } else {
        crate::seats::judged(app).await
    };
    let mut defaults = BTreeMap::new();
    for tool in looked.near.keys().chain(looked.used_up.keys()) {
        let model = crate::models::default_for(app, tool).await;
        defaults.insert(tool.clone(), model.unwrap_or_default());
    }
    // A selector switches a pool this Host can judge only where it has the tool that lists the
    // seats; without one, each tool is one account, its whole pool.
    let told = app.seats.told();
    let selectors = app.pools.iter().filter(|pool| told && pool.has_selector());
    let rows = Rows {
        looked,
        accounts: app.config.accounts,
        selectors: selectors.map(|pool| pool.tool()).collect(),
        desk,
        defaults,
    };
    let asking = rows.looked.near.keys().chain(rows.looked.used_up.keys());
    for tool in asking {
        ask_reading(app, &rows, tool);
    }
    rows
}

/// Reads the seats beside whoever asked, for a tool whose reading was old, and keeps whether the
/// reading of it is fresh after: a tool that keeps failing is read less often ([`Desk::may_read`]).
fn read_for(app: &crate::edge::App, tool: &str) {
    let app = app.clone();
    let tool = tool.to_string();
    tokio::spawn(async move {
        crate::seats::read_now(&app).await;
        let desk = crate::seats::judged(&app).await;
        let fresh = clarp_kernel::quota_near::fresh_until(&tool, &desk).is_some();
        app.limits.read_done(fresh);
    });
}

/// Why a receipt of the Quota keeper is not delivered on a Host that switches the seats itself
/// (`quota_keeper`), by the rule of the agents' rows: of a tool with a pool only (`verdicts`
/// holds those), where another seat would take the turn, or, of a window that runs low, where
/// that cannot be known. `None`: it is told. A tool the Host keeps no pool of (Antigravity) is
/// told as before.
pub(crate) fn pool_cancels(
    verdicts: &BTreeMap<String, Vec<Verdicts>>,
    provider: &str,
    spent: bool,
) -> Option<&'static str> {
    use clarp_kernel::quota_near::Failover;
    // Of each model the tool runs for an agent: told where the turn of any of them would find
    // no other seat.
    let all = verdicts.get(provider).filter(|all| !all.is_empty())?;
    if all.iter().any(|verdict| verdict.tells(spent)) {
        return None;
    }
    let judged = |verdict: &Verdicts| if spent { verdict.used_up } else { verdict.near };
    Some(
        if all.iter().all(|verdict| judged(verdict) == Failover::Spare) {
            POOL_TAKES_IT
        } else {
            POOL_NOT_KNOWN
        },
    )
}

/// Why a receipt is not delivered where another seat of the tool's pool would take the turn.
pub(crate) const POOL_TAKES_IT: &str =
    "Another seat of the pool would take the turn; the Host moves to it";
/// Why a receipt that a window runs low is not delivered where whether another seat would take
/// the turn cannot be told: a warning is for a pool near its end.
pub(crate) const POOL_NOT_KNOWN: &str = "Whether another seat of the pool would take the turn could not be told; no warning is given on that";

/// Whether another seat of a tool's pool would take a turn of one model, judged now as the
/// agents' rows judge it: from an account near a limit, and from one used up.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Verdicts {
    pub near: clarp_kernel::quota_near::Failover,
    pub used_up: clarp_kernel::quota_near::Failover,
}

impl Verdicts {
    /// Whether a notice of the account in use is told, as a row would say it: one that the
    /// window runs low only where no other seat would take the turn (a warning that cannot be
    /// known to hold is not given); one that nothing is left, unless another seat would take
    /// it.
    pub fn tells(self, spent: bool) -> bool {
        use clarp_kernel::quota_near::Failover;
        if spent {
            self.used_up != Failover::Spare
        } else {
            self.near == Failover::None
        }
    }
}

/// Whether another seat of a tool's pool would take a turn, for each model the tool runs for an
/// agent (its own, else the tool's default), judged now on the desk as it is kept; where the
/// reading is old, the seats are read too ([`ask_reading`]), for the next look.
pub(crate) async fn verdicts(app: &crate::edge::App, tool: &str) -> Vec<Verdicts> {
    let desk = crate::seats::judged(app).await;
    let default = crate::models::default_for(app, tool)
        .await
        .unwrap_or_default();
    // The models the tool runs for its agents: each one's own, else the tool's default.
    let directory = app.fleet.directory();
    let agents = directory.members.iter().chain(&directory.janitors);
    let mut models: std::collections::BTreeSet<String> = agents
        .filter(|member| member.record.archived_at_ms.is_none() && member.record.backend == tool)
        .map(|member| {
            let own = &member.record.model;
            if own.is_empty() {
                default.clone()
            } else {
                own.clone()
            }
        })
        .collect();
    if models.is_empty() {
        models.insert(default);
    }
    let accounts = app.config.accounts;
    // As the agents' rows: a selector counts only where the Host can read the seats.
    let selector = app.seats.told()
        && app
            .pools
            .iter()
            .any(|pool| pool.tool() == tool && pool.has_selector());
    let old = clarp_kernel::quota_near::needs_reading(accounts, tool, selector, &desk);
    if old && app.seats.told() && app.limits.may_read(app.clock.now_ms()) {
        read_for(app, tool);
    }
    models
        .iter()
        .map(|model| Verdicts {
            near: clarp_kernel::quota_near::failover(accounts, tool, model, selector, &desk),
            used_up: clarp_kernel::quota_near::used_up_failover(
                accounts, tool, model, selector, &desk,
            )
            .0,
        })
        .collect()
}

/// A tool's account is near a limit or used up, and whether another seat would take the turn
/// cannot be said, as the reading of the seats is old or not there: the seats are read now,
/// beside whoever asked, once a minute at most for the tool, and when the reading is in, the
/// rows are judged again and the apps told where that changes them ([`look_again`]). Until
/// then a near row says nothing and a used-up one stands (`failover: unknown`).
fn ask_reading(app: &crate::edge::App, rows: &Rows, tool: &str) {
    let selector = rows.selectors.contains(tool);
    let old = clarp_kernel::quota_near::needs_reading(rows.accounts, tool, selector, &rows.desk);
    // A Host told no tool that knows the seats has nothing to read them with.
    if old && app.seats.told() && app.limits.may_read(app.clock.now_ms()) {
        read_for(app, tool);
    }
}

/// The accounts are looked at again, and whether another seat would take the turns of a tool
/// that is near a limit or used up is judged again: for each model that an agent of the tool
/// runs, its own or the tool's default; and for a used-up one, when the pool regains room.
/// Where that is not as the apps were last told it, they are told to read their agents' rows
/// again. What changes it: a reading of the seats, a seat that is switched to, a reading that
/// grows old, a window of a seat that begins anew. So this is done after each reading and each
/// switch from the desk or the switcher, and by the watch.
pub async fn look_again(app: &crate::edge::App) {
    let rows = rows(app).await;
    let directory = app.fleet.directory();
    let agents = directory.members.iter().chain(&directory.janitors);
    let mut now: Told = BTreeMap::new();
    let at = app.clock.now_ms();
    let (mut regained, mut regains_first): (Option<i64>, Option<i64>) = (None, None);
    for member in agents.filter(|member| member.record.archived_at_ms.is_none()) {
        let tool = &member.record.backend;
        let model = rows.model(tool, &member.record.model).to_string();
        let judged = if rows.looked.used_up.contains_key(tool) {
            let (failover, regains) = rows.used_up_failover(tool, &model);
            // A moment that passed: a seat regained room the reading does not show yet.
            let soonest =
                |first: Option<i64>, at: i64| Some(first.map_or(at, |first| first.min(at)));
            match regains {
                Some(moment) if moment <= at => regained = soonest(regained, moment),
                Some(moment) => regains_first = soonest(regains_first, moment),
                None => {}
            }
            // To the minute, as the rows' resets are compared ([`Desk::looked`]).
            (
                failover.word(),
                regains.map(|ms| (ms + 30_000).div_euclid(60_000)),
            )
        } else if rows.looked.near.contains_key(tool) {
            (rows.failover(tool, &model).word(), None)
        } else {
            continue;
        };
        now.insert((tool.clone(), model), judged);
    }
    // A seat of the pool that regains room clears a used-up row: looked at again then, and
    // once it has, the seats are read again, as the reading before does not show it.
    app.limits.wake_by(regains_first, at);
    if let Some(moment) = regained
        && app.limits.read_once_for(moment)
    {
        crate::seats::read_again(app);
    }
    judge_pools(app, &rows).await;
    let mut told = app
        .limits
        .failover
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let changed = *told != now;
    *told = now;
    drop(told);
    if changed {
        let again = json!({ "type": "agent-roster", "kind": "backend-quota" });
        app.hub.publish(again, app.clock.now_ms());
    }
}

/// Judges for each tool whose limits are told whether another seat of its pool would take a turn
/// on its default model from an account that is used up, and keeps it for the tool's hard
/// limits ([`Desk::pooled`]): until the reading of the seats grows old, and five minutes at
/// most, as the watch judges it again by then.
async fn judge_pools(app: &crate::edge::App, rows: &Rows) {
    let now = app.clock.now_ms();
    let desk = if rows.desk.is_null() {
        crate::seats::judged(app).await
    } else {
        rows.desk.clone()
    };
    let mut judged = BTreeMap::new();
    for tool in [CODEX, CLAUDE] {
        let model = crate::models::default_for(app, tool)
            .await
            .unwrap_or_default();
        let selector = rows.selectors.contains(tool);
        let pooled = judge(rows.accounts, (tool, &model), selector, &desk, now);
        judged.insert(tool.to_string(), pooled);
    }
    let releases: Vec<Value> = judged
        .iter()
        .filter_map(|(tool, pooled)| app.limits.release(tool, pooled, now))
        .collect();
    *app.limits
        .pooled
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = judged;
    // A hard limit the pool was to take, which it can no longer: told now.
    for event in releases {
        app.hub.publish(event, now);
    }
}

/// Whether another seat of a tool's pool would take a turn of `model` from its used-up account,
/// by the desk the Host judges by (`seats::judged`), and until when that holds: until the reading
/// of the seats grows old, and five minutes at most; with the seat the tool is on.
pub(super) fn judge(
    accounts: clarp_kernel::recovery::Accounts,
    (tool, model): (&str, &str),
    selector: bool,
    desk: &Value,
    now: i64,
) -> Pooled {
    let (failover, regains) =
        clarp_kernel::quota_near::used_up_failover(accounts, tool, model, selector, desk);
    let near = clarp_kernel::quota_near::failover(accounts, tool, model, selector, desk);
    let most = now + i64::try_from(LOOKED_EVERY.as_millis()).unwrap_or(i64::MAX);
    let fresh = clarp_kernel::quota_near::fresh_until(tool, desk);
    Pooled {
        failover,
        near,
        regains,
        until_ms: fresh.map_or(most, |fresh| fresh.min(most)),
        seat: clarp_kernel::quota_near::seat_in_use(tool, desk),
    }
}

/// That an account is used up or near a limit stops being so with time, and nothing happens
/// when it does: what was said of it grows old, its window begins anew; and so does whether
/// another seat would take a turn, as the reading of the seats grows old. So it is looked at
/// now and then (every five minutes, as the Python Host looks, and a second after the first
/// window an agent's row names begins anew), and an app that shows such an account is told to
/// look again.
pub fn watch(app: &crate::edge::App) {
    let app = app.clone();
    tokio::spawn(async move {
        // Once at the start: what the tools' limits are told by is judged from the first.
        look_again(&app).await;
        loop {
            let wait = app.limits.next_look(app.clock.now_ms());
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                // A window named sooner than the one waited for: wait for that one.
                () = app.limits.woken.notified() => continue,
            }
            look_again(&app).await;
        }
    });
}
