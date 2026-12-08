//! What this Host's own turns used: the tally, and what an app's usage screen is told.
//!
//! When a turn ends, its agent's thread says here what the tool said the turn took in and
//! gave out ([`Tally::ended`]). It is kept with the fleet, each turn under a name of its
//! own, so that a turn that is told twice (a Host that starts again tells the last turn of
//! each agent once more) is counted once; what is older than the longest window is let go.
//! The use belongs to the Host and not to an agent: an agent that is removed takes none of
//! it along.
//!
//! `GET /backend-usage` answers with the sums ([`clarp_kernel::usage`], the Python Host's
//! rule) for each tool this Host runs. That is what was spent through this Host. How much
//! of an account is left comes from the tools' streams and, with `--ask-usage`, the
//! provider collectors. Their windows and limits share the same quota desk.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::State;
use axum::routing::get;
use axum::{Extension, Json, Router};
use clarp_kernel::conversation::LimitsSaid;
use clarp_kernel::usage::{self, Used};
use clarp_ports::clock::Clock;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::edge::{App, Principal};
use crate::fleet::FleetHandle;
use crate::hub::Hub;
use crate::pairing::Scope;
use crate::quota;

pub(crate) mod opencode;

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    // A turn's use, one for every turn within the longest window, listed after a turn and when
    // shown, never at the start: judged when read.
    crate::kept::Kind::book(KIND, crate::kept::Key::Plain, crate::kept::fits::<Used>).when_read(),
    crate::kept::Kind::book(SINCE, crate::kept::Key::Plain, since_fits),
];

/// Whether bytes are the moment counting began, as this desk reads it: a number, as text.
fn since_fits(kept: &[u8]) -> bool {
    std::str::from_utf8(kept).is_ok_and(|text| text.parse::<i64>().is_ok())
}

/// The kind of thing a turn's use is, among what is left with the fleet.
const KIND: &str = "used";
/// And the kind of the moment from which this Host has counted.
const SINCE: &str = "counted-since";
/// The tools this Host runs, in the order an app lists them.
const TOOLS: [&str; 8] = [
    "claude", "codex", "agy", "agy-acp", "grok", "opencode", "deepseek", "muse",
];
/// After how many turns what is too old to count is looked for and let go.
const LOOKED_OVER_EVERY: u32 = 200;
/// What is said where an app looks for how much of an account is left.
const NOT_ASKED: &str =
    "This Host counts what its own turns used and asks no provider how much of an account is left";

/// What is on its way to whoever keeps count.
#[derive(Debug, PartialEq)]
pub enum Told {
    /// What a turn used, and the name it is kept under.
    Used(String, Used),
    /// A turn of a tool ended this way, in this session of the tool's own: what the tool
    /// wrote of its account meanwhile is to be read.
    Over {
        tool: String,
        session: String,
        how: quota::Ending,
        /// What the tool said of its account's windows during the turn, where it said so.
        said: Option<LimitsSaid>,
    },
}

/// Monotonic epoch bumped whenever turn usage or tool-end quota observations are queued or persisted.
static USAGE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Current usage mutation epoch for `/backend-usage` cache invalidation.
pub(crate) fn epoch() -> u64 {
    USAGE_EPOCH.load(Ordering::Acquire)
}

fn bump_epoch() {
    USAGE_EPOCH.fetch_add(1, Ordering::Release);
}

/// The way to the tally, for an agent's thread.
#[derive(Clone)]
pub struct Tally {
    tx: mpsc::UnboundedSender<Told>,
}

/// The way to the tally and what is said into it, for whoever keeps it once the fleet runs.
pub fn tally() -> (Tally, mpsc::UnboundedReceiver<Told>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Tally { tx }, rx)
}

impl Tally {
    /// A turn of an agent ended, and its tool said what it used. Does not wait.
    pub fn ended(&self, agent_id: &str, turn: u64, used: Used) {
        // Named by when it ended first, so that the oldest are found first.
        let name = format!("{:013}-{agent_id}-{turn}", used.at_ms.max(0));
        bump_epoch();
        let _ = self.tx.send(Told::Used(name, used));
    }

    /// A turn of a tool ended in a session of the tool's own, whatever became of the turn:
    /// a tool that writes what is left of its account wrote it there. Does not wait.
    pub fn over(&self, tool: &str, session: &str, how: quota::Ending, said: Option<LimitsSaid>) {
        let (tool, session) = (tool.to_string(), session.to_string());
        bump_epoch();
        let _ = self.tx.send(Told::Over {
            tool,
            session,
            how,
            said,
        });
    }
}

/// What the one that keeps count works with, beside the fleet.
pub struct Works {
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub hub: Arc<Hub>,
    /// What the tools said is left of their accounts.
    pub limits: Arc<quota::Desk>,
    /// Which Host this is.
    pub server_id: String,
}

/// The name under which everything is kept that ended before this moment.
fn before(at_ms: i64) -> String {
    format!("{:013}", at_ms.max(0))
}

/// From when this Host has counted what turns cost: the moment it first kept count, which
/// is kept from then on. This Host has told a turn's own share of a session's cost for as
/// long as it has counted, so every cost it keeps is one turn's.
async fn since(fleet: &FleetHandle, now_ms: i64) -> i64 {
    let kept = fleet.kept_all(SINCE).await.unwrap_or_default();
    let read = |written: &Vec<u8>| std::str::from_utf8(written).ok()?.parse::<i64>().ok();
    if let Some(at) = kept.first().and_then(|(_, written)| read(written)) {
        return at;
    }
    let written = now_ms.to_string().into_bytes();
    fleet
        .keep_said(SINCE, "at".to_string(), Some(written))
        .await;
    now_ms
}

/// Keeps what turns used with the fleet as it is told, and now and then lets go of what
/// ended longer ago than the longest window; and has what a tool wrote of its account read
/// when a turn of the tool is over. Ends when no agent can tell any more.
pub async fn keep(fleet: FleetHandle, mut told: mpsc::UnboundedReceiver<Told>, works: Works) {
    let clock = &works.clock;
    let home = crate::config::home();
    since(&fleet, clock.now_ms()).await;
    // The first thing told is followed by a look for what is too old.
    let mut since_looked = LOOKED_OVER_EVERY;
    while let Some(told) = told.recv().await {
        let (name, used) = match told {
            Told::Used(name, used) => (name, used),
            Told::Over {
                tool,
                session,
                how,
                said,
            } => {
                let with = quota::With {
                    fleet: &fleet,
                    hub: &works.hub,
                    server_id: &works.server_id,
                    home: &home,
                    now_ms: clock.now_ms(),
                };
                let ended = works.limits.turn_ended(with, &tool, &session, how, said);
                ended.await;
                bump_epoch();
                continue;
            }
        };
        let Ok(written) = serde_json::to_vec(&used) else {
            continue;
        };
        fleet.keep_said(KIND, name, Some(written)).await;
        bump_epoch();
        since_looked += 1;
        if since_looked < LOOKED_OVER_EVERY {
            continue;
        }
        since_looked = 0;
        let too_old = before(clock.now_ms() - usage::KEPT_FOR_MS);
        // Kept in the order of their names, which begin with when they ended.
        let deletes: Vec<(&'static str, String)> = fleet
            .kept_listed(KIND)
            .await
            .unwrap_or_default()
            .into_iter()
            .take_while(|(name, _)| *name < too_old)
            .map(|(name, _)| (KIND, name))
            .collect();
        if !deletes.is_empty() {
            if let Err(why) = fleet.change_together(Vec::new(), deletes).await {
                fleet.unkept(KIND, &why.0);
            } else {
                bump_epoch();
            }
        }
    }
}

/// `GET /backend-usage`: what this Host's turns used on each tool, over the last five hours
/// and the last seven days, and what a tool said is left of its account, in the Python
/// Host's fields.
async fn told(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Query(query): axum::extract::Query<Vec<(String, String)>>,
) -> Json<Value> {
    let force = query.iter().any(|(k, v)| {
        k == "refresh" && matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true")
    });
    let accounts = matches!(
        principal,
        Principal::Administrator
            | Principal::Device {
                scope: Scope::Full,
                ..
            }
    );
    Json(view_for(&app, force, accounts).await)
}

/// What `GET /backend-usage` answers: the providers are asked first only on a Host that was
/// told to ask them (`--ask-usage`), and asked again before their time only where `force`.
/// What the Quota keeper reads, as the Python Host's reads `get_backend_usage()`.
pub(crate) async fn view(app: &App, force: bool) -> Value {
    view_for(app, force, false).await
}

async fn view_for(app: &App, force: bool, accounts: bool) -> Value {
    let home = crate::config::home();
    let mut events = Vec::new();
    if app.config.ask_usage {
        if force || !app.limits.has_observations(app, &home).await {
            events = app.limits.refresh(app, &home, force).await;
        } else {
            app.limits
                .trigger_background_refresh(app.clone(), home.clone());
        }
    }
    let now = app.clock.now_ms();
    let with = quota::With {
        fleet: &app.fleet,
        hub: &app.hub,
        server_id: &app.server_id,
        home: &home,
        now_ms: now,
    };
    let left = app.limits.asked(with, quota::CODEX).await;
    events.extend(left.events);
    let agy = app.limits.asked_agy(with).await;
    let of_claude = app.limits.asked_claude(with).await;
    let kept = app.fleet.kept_listed(KIND).await.unwrap_or_default();
    let kept: Vec<Used> = kept
        .iter()
        .filter_map(|(_, written)| serde_json::from_slice(written).ok())
        .collect();
    let since = since(&app.fleet, now).await;
    let backends: Vec<Value> = TOOLS
        .iter()
        .map(|tool| {
            let totals = usage::totals(&kept, tool, (now, since));
            let ended_at = totals["last_turn_at"]
                .as_i64()
                .map(crate::wire::to_the_second);
            let counted = usage::row(tool, &totals, now, ended_at);
            // A tool that said what is left of its account: that is its row, with the sums
            // of this Host's own counting beside it.
            let said =
                Some(&left.row).filter(|row| *tool == quota::CODEX && row["source"] != "none");
            match said.cloned() {
                Some(mut row) => {
                    row["totals"] = counted["totals"].clone();
                    row
                }
                None => counted,
            }
        })
        .collect();
    // The seats as they were last read, for the summary of each tool's pool.
    let desk = crate::seats::judged(app).await;
    let providers: Map<String, Value> = TOOLS
        .iter()
        .map(|tool| {
            let mut provider = provider_row(
                tool,
                Accounts {
                    codex: &left.provider,
                    claude: &of_claude,
                    agy: &agy,
                },
                app.config.ask_usage,
                &app.server_id,
            );
            // A tool with a pool of seats: how many have room, which is in use, and when a
            // used-up one regains room (`clarp_kernel::quota_near::pool`).
            if let Some(pool) = clarp_kernel::quota_near::pool(tool, &desk) {
                provider["pool"] = pool;
            }
            ((*tool).to_string(), provider)
        })
        .collect();
    let mut answer = json!({
        "backends": backends,
        "capability_catalog_schema_version": 2,
        "computer_id": app.server_id,
        "limit_events": events,
        "observed_at": crate::wire::iso(now),
        "providers": providers,
        "schema_version": 1,
    });
    if accounts {
        answer["opencode_provider_usage"] = json!(
            app.limits
                .opencode_usage
                .view(
                    &home,
                    &kept,
                    app.config.ask_usage,
                    app.config.usage_loopback,
                    now
                )
                .await
        );
    }
    answer
}

/// What the accounts that are read said of themselves: Codex's, Claude's and Antigravity's.
struct Accounts<'a> {
    codex: &'a Value,
    claude: &'a Value,
    agy: &'a Value,
}

/// Whose account a tool's turns use: its own, or that of the tool it runs through
/// (Antigravity over ACP runs on Antigravity's account; DeepSeek runs through OpenCode).
fn account_of(tool: &str) -> &str {
    match clarp_backend::by_id(tool).and_then(|backend| backend.runs_through()) {
        Some(through) => through,
        None => tool,
    }
}

/// A tool's row in `providers`: what its own account said where it is read (Codex, Claude,
/// and Antigravity once asked, for each tool on Antigravity's account), and otherwise that no
/// provider is asked. Grok, OpenCode, DeepSeek and Muse once carried Antigravity's windows as
/// their own; no tool shows another account's windows now.
fn provider_row(tool: &str, accounts: Accounts<'_>, asks: bool, server_id: &str) -> Value {
    match account_of(tool) {
        quota::CODEX => accounts.codex.clone(),
        quota::CLAUDE => accounts.claude.clone(),
        "agy" if asks || !accounts.agy["observed_at"].is_null() => accounts.agy.clone(),
        _ => json!({
            "freshness": "unknown", "observed_at": null, "provider_id": tool,
            "provider_instance_id": format!("{server_id}:{tool}"),
            "source": { "detail": NOT_ASKED, "kind": "unavailable" },
            "windows": [],
        }),
    }
}

pub fn routes() -> Router<App> {
    Router::new().route("/backend-usage", get(told))
}

/// Loads all persisted turn usage records and current fleet lineage for helper cost rollups
/// (issue 903).
async fn load_usage_and_lineage(
    app: &App,
) -> (
    Vec<Used>,
    std::collections::BTreeMap<String, (Option<String>, Option<String>)>,
) {
    let kept = app.fleet.kept_listed(KIND).await.unwrap_or_default();
    let records: Vec<Used> = kept
        .into_iter()
        .filter_map(|(_, bytes)| serde_json::from_slice::<Used>(&bytes).ok())
        .collect();
    let directory = app.fleet.directory();
    let mut lineage = std::collections::BTreeMap::new();
    for member in directory.members.iter().chain(&directory.janitors) {
        if member.record.parent_agent_id.is_some() {
            lineage.insert(
                member.record.agent_id.clone(),
                (
                    member.record.parent_agent_id.clone(),
                    member.record.parent_turn_id.clone(),
                ),
            );
        }
    }
    (records, lineage)
}

/// Descendant helper turn costs aggregated per launching parent turn ID (issue 903).
pub async fn helper_turn_costs(
    app: &App,
    agent_id: &str,
) -> std::collections::BTreeMap<String, usage::TurnHelperCost> {
    let (records, lineage) = load_usage_and_lineage(app).await;
    usage::helper_costs_for_agent(agent_id, &records, &lineage)
}

/// Daily own + helper token and cost rollup for one agent (issue 903).
pub async fn daily_cost_for_agent(app: &App, agent_id: &str) -> Value {
    let (records, lineage) = load_usage_and_lineage(app).await;
    usage::daily_agent_cost(agent_id, &records, &lineage, app.clock.now_ms())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_turns_moment_is_written_as_the_python_host_writes_it() {
        let vectors: Value = serde_json::from_str(include_str!(
            "../../clarp-kernel/tests/fixtures/usage-vectors.json"
        ))
        .unwrap();
        let mut moments = 0;
        for story in vectors["stories"].as_array().unwrap() {
            for asked in story["asked"].as_array().unwrap() {
                let Some(at) = asked["totals"]["claude"]["last_turn_at"].as_i64() else {
                    continue;
                };
                assert_eq!(
                    asked["row"]["fetched_at"],
                    crate::wire::to_the_second(at),
                    "{}",
                    story["name"]
                );
                moments += 1;
            }
        }
        assert_eq!(moments, 13);
    }

    #[test]
    fn a_tools_usage_row_is_its_own_accounts_and_never_another_tools() {
        let codex = json!({"provider_id": "codex", "windows": [{"kind": "five_hour"}]});
        let claude = json!({"provider_id": "claude", "windows": []});
        let agy = json!({
            "provider_id": "agy", "observed_at": "2026-11-24T23:56:11Z",
            "windows": [{"label": "Gemini Models", "used_percentage": 37.7}],
        });
        let accounts = || Accounts {
            codex: &codex,
            claude: &claude,
            agy: &agy,
        };
        let row = |tool| provider_row(tool, accounts(), true, "s");
        assert_eq!(row("codex"), codex);
        assert_eq!(row("claude"), claude);
        assert_eq!(row("agy"), agy);
        // Antigravity over ACP runs on Antigravity's account.
        assert_eq!(row("agy-acp"), agy);
        // Before 25 Nov 2026 these four showed Antigravity's Gemini windows as theirs.
        for tool in ["grok", "opencode", "deepseek", "muse"] {
            let told = row(tool);
            assert_eq!(told["provider_id"], tool, "{tool}");
            assert_eq!(told["provider_instance_id"], format!("s:{tool}"), "{tool}");
            assert_eq!(told["source"]["kind"], "unavailable", "{tool}");
            assert_eq!(told["windows"], json!([]), "{tool}");
        }
        // Antigravity not asked and never read: its own row says so as well.
        let unread = json!({"observed_at": null});
        let quiet = Accounts {
            codex: &codex,
            claude: &claude,
            agy: &unread,
        };
        let told = provider_row("agy", quiet, false, "s");
        assert_eq!(told["provider_id"], "agy");
        assert_eq!(told["source"]["kind"], "unavailable");
    }

    #[test]
    fn a_turns_use_is_kept_under_a_name_that_begins_with_when_it_ended() {
        let (tally, mut told) = tally();
        let tokens = (Some(5), Some(7));
        let used = Used::said("claude", 1_800_000_000_123, tokens, None, false).unwrap();
        tally.ended("a1b2", 9, used.clone());
        tally.ended("a1b2", 9, used);
        let mut named = || match told.try_recv().unwrap() {
            Told::Used(name, _) => name,
            other => panic!("{other:?}"),
        };
        let (first, again) = (named(), named());
        assert_eq!(first, "1800000000123-a1b2-9");
        assert_eq!(first, again, "told twice, it is one name: counted once");
        assert!(before(1_800_000_000_124) > first && before(1_800_000_000_123) < first);
        assert_eq!(before(-5), "0000000000000");
        // And a turn that is over says in which session of its tool it was.
        tally.over("codex", "a-thread", quota::Ending::Completed(7), None);
        let over = Told::Over {
            tool: "codex".to_string(),
            session: "a-thread".to_string(),
            how: quota::Ending::Completed(7),
            said: None,
        };
        assert_eq!(told.try_recv().unwrap(), over);
    }

    #[test]
    fn tally_notifications_advance_usage_epoch() {
        let (tally, mut told) = tally();
        let e0 = epoch();
        let used =
            Used::said("claude", 1_800_000_000_123, (Some(5), Some(7)), None, false).unwrap();
        tally.ended("a1b2", 1, used);
        let e1 = epoch();
        assert!(e1 > e0);
        tally.over("codex", "a-thread", quota::Ending::Completed(7), None);
        let e2 = epoch();
        assert!(e2 > e1);
        assert!(told.try_recv().is_ok());
        assert!(told.try_recv().is_ok());
    }
}
