//! What a Host's own turns used.
//!
//! Every tool ends a turn by saying what the turn took in and gave out, in tokens, and
//! some say what it cost. The Host keeps that for each turn, and an app's usage screen is
//! told the sums over the last five hours and the last seven days: how many turns, what
//! they took in and gave out, what they cost where a tool said so. It is what was spent
//! through this Host, and not how much of an account is left: no tool says that at the end
//! of a turn.
//!
//! A tool may tell, with a turn's end, what its whole session has cost so far and not the
//! turn's share (Claude Code does): then a turn cost what that total grew by, and where
//! what it stood at before is not known, or it fell, what the turn cost is not known. Such
//! a turn is counted all the same; only its cost is in no sum.
//!
//! The rules are the Python Host's (`server/lib/turn_usage.py`, and the row an app is
//! given, `backend_usage_claude.py`, `_claude_response_row`), held by
//! `tests/fixtures/usage-vectors.json`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The windows the sums are told for: their names, as an app knows them, and how long
/// each is, in milliseconds. They are named after the windows providers count in and are
/// plain spans of time back from now.
pub const WINDOWS: [(&str, i64); 2] = [
    ("five_hour", 5 * 60 * 60 * 1_000),
    ("seven_day", 7 * 24 * 60 * 60 * 1_000),
];
/// How long what a turn used is kept: as long as the longest window.
pub const KEPT_FOR_MS: i64 = WINDOWS[1].1;
/// How old the newest turn may be for the sums to be told as fresh.
pub const FRESH_FOR_MS: i64 = 60 * 60 * 1_000;
/// Where the sums come from, as an app is told.
pub const SOURCE: &str = "clarp-turn-accounting";
/// What is said where no turn of a tool was counted yet.
pub const NONE_YET: &str = "no turns recorded yet";

/// The amounts OpenCode reported for a provider's steps in one turn. Unknown
/// provenance and unreported amounts are represented independently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUse {
    pub provider_id: Option<String>,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub cost_micros: Option<u64>,
}

/// What one turn used, as its tool said when the turn ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Used {
    /// The tool the turn ran on.
    pub tool: String,
    /// When the turn ended.
    pub at_ms: i64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ProviderUse>,
    /// Agent that ran this turn (issue 903).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Turn trace id (or numeric turn id) matching `/log`'s `turn.turn_id` (issue 903).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Direct parent agent id when this turn ran on a helper (issue 903).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    /// Parent turn id that launched this helper, when known (issue 903).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
}

impl Used {
    /// What a turn used, from what its tool said of it. `None` where the tool said
    /// nothing of the three: a turn that failed early says none, and is not counted.
    /// `told_a_total`: the tool said what its session has cost so far; then the turn is
    /// counted whatever is known of its own share.
    pub fn said(
        tool: &str,
        at_ms: i64,
        (tokens_in, tokens_out): (Option<u64>, Option<u64>),
        cost_usd: Option<f64>,
        told_a_total: bool,
    ) -> Option<Self> {
        if tokens_in.is_none() && tokens_out.is_none() && cost_usd.is_none() && !told_a_total {
            return None;
        }
        Some(Self {
            tool: tool.to_string(),
            at_ms,
            tokens_in: tokens_in.unwrap_or(0),
            tokens_out: tokens_out.unwrap_or(0),
            cost_usd,
            providers: Vec::new(),
            agent_id: None,
            turn_id: None,
            parent_agent_id: None,
            parent_turn_id: None,
        })
    }
}

/// Whether a tool tells with a turn's end what its whole session has cost so far, and not
/// what the turn cost.
pub fn tells_a_total(tool: &str) -> bool {
    tool == "claude"
}

/// What a turn cost, of a tool that tells what its session has cost so far: what the total
/// grew by since it was told last, in millionths of a dollar. `stood_at`: what it was told
/// last for this session (nothing for one that begins with the turn), where that is known.
/// Not known where that is not, and where the total fell.
pub fn rise(stood_at: Option<u64>, total: u64) -> Option<u64> {
    stood_at.and_then(|before| total.checked_sub(before))
}

/// What a turn took in and gave out, of a tool that tells with a turn's end what its whole
/// conversation has taken so far and not the turn's share (Codex, `codex exec --json`): what
/// each half of that total grew by from where the turn began. `None` where where it began is
/// not known (a conversation this Host did not begin and kept no total of), or a half fell.
/// The Python Host, which hears every call of a turn with what that call took, measures from
/// where its first call says the turn began (its PR 413): the same where nothing happened to
/// the conversation between two turns, held by `tests/fixtures/codex-turn-usage-vectors.json`.
pub fn share(began_at: Option<(u64, u64)>, total: (u64, u64)) -> Option<(u64, u64)> {
    let (began_in, began_out) = began_at?;
    Some((
        total.0.checked_sub(began_in)?,
        total.1.checked_sub(began_out)?,
    ))
}

/// A tool's sums over each window, and when its newest turn ended (`last_turn_at`; `null`
/// where none is kept). A window holds the turns that ended less than its length ago. The
/// cost of a window is told only where a turn in it said one. Of a tool that tells its
/// session's total, also from when its cost is counted turn by turn (`since_ms`).
pub fn totals<'a>(
    turns: impl IntoIterator<Item = &'a Used>,
    tool: &str,
    (now_ms, since_ms): (i64, i64),
) -> Value {
    let of_the_tool: Vec<&Used> = turns.into_iter().filter(|used| used.tool == tool).collect();
    let mut windows = Map::new();
    for (name, span_ms) in WINDOWS {
        let within = || {
            of_the_tool
                .iter()
                .filter(|used| used.at_ms > now_ms - span_ms)
        };
        let costs: Vec<f64> = within().filter_map(|used| used.cost_usd).collect();
        let cost = (!costs.is_empty()).then(|| costs.iter().sum::<f64>());
        let window = json!({
            "turns": within().count(),
            "tokens_in": within().map(|used| used.tokens_in).sum::<u64>(),
            "tokens_out": within().map(|used| used.tokens_out).sum::<u64>(),
            "cost_usd": cost,
            "window_minutes": span_ms / 60_000,
        });
        windows.insert(name.to_string(), window);
    }
    let newest = of_the_tool.iter().map(|used| used.at_ms).max();
    let mut totals = json!({ "windows": windows, "last_turn_at": newest.filter(|at| *at != 0) });
    if tells_a_total(tool) {
        totals["cost_activation_ms"] = json!(since_ms);
    }
    totals
}

/// The row an app's usage screen is given for a tool, from its sums: no share of an
/// account (`used_percentage` and `resets_at` are `null`, `windows` empty, so that an app
/// written for a quota shows that it is not known), the sums as `totals`, and how fresh
/// they are by the age of the newest turn. `ended_at`: the moment the newest turn ended as
/// the Host writes a moment, where there is one.
pub fn row(tool: &str, totals: &Value, now_ms: i64, ended_at: Option<String>) -> Value {
    let newest = totals["last_turn_at"].as_i64();
    let freshness = match newest {
        None => "unknown",
        Some(at) if now_ms - at <= FRESH_FOR_MS => "fresh",
        Some(_) => "stale",
    };
    let mut row = json!({
        "backend": tool,
        "used_percentage": null,
        "resets_at": null,
        "source": SOURCE,
        "fetched_at": newest.and(ended_at),
        "freshness": freshness,
        "error": if newest.is_some() { "" } else { NONE_YET },
        "windows": {},
        "totals": totals["windows"],
    });
    if let Some(since) = totals.get("cost_activation_ms") {
        row["cost_activation_ms"] = since.clone();
    }
    row
}

/// Aggregated descendant helper usage rolled up onto a launching parent turn (issue 903).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnHelperCost {
    pub helper_tokens_in: u64,
    pub helper_tokens_out: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper_cost_usd: Option<f64>,
    pub helper_turns: u64,
}

/// Resolves the root `(direct_child_under_target, parent_turn_id)` for a helper `agent_id` by
/// walking up the `lineage` map (`agent_id -> (parent_agent_id, parent_turn_id)`).
fn root_turn_under(
    target_agent_id: &str,
    start_agent_id: &str,
    lineage: &std::collections::BTreeMap<String, (Option<String>, Option<String>)>,
) -> Option<String> {
    let mut cur = start_agent_id;
    let mut depth = 0usize;
    while depth < 32 {
        depth += 1;
        let (parent_id, parent_turn) = lineage.get(cur)?;
        let parent_id = parent_id.as_deref()?;
        if parent_id == target_agent_id {
            return parent_turn.clone();
        }
        cur = parent_id;
    }
    None
}

/// Whether `start_agent_id` is a descendant helper of `target_agent_id`.
fn is_descendant_of(
    target_agent_id: &str,
    start_agent_id: &str,
    lineage: &std::collections::BTreeMap<String, (Option<String>, Option<String>)>,
) -> bool {
    let mut cur = start_agent_id;
    let mut depth = 0usize;
    while depth < 32 {
        depth += 1;
        let Some((Some(parent_id), _)) = lineage.get(cur) else {
            return false;
        };
        if parent_id == target_agent_id {
            return true;
        }
        cur = parent_id.as_str();
    }
    false
}

/// Aggregates all descendant helper turns onto the parent turn IDs of `agent_id` (issue 903).
pub fn helper_costs_for_agent(
    agent_id: &str,
    records: &[Used],
    extra_lineage: &std::collections::BTreeMap<String, (Option<String>, Option<String>)>,
) -> std::collections::BTreeMap<String, TurnHelperCost> {
    let mut lineage = extra_lineage.clone();
    for rec in records {
        if let Some(aid) = rec.agent_id.as_deref()
            && !lineage.contains_key(aid)
            && rec.parent_agent_id.is_some()
        {
            lineage.insert(
                aid.to_owned(),
                (rec.parent_agent_id.clone(), rec.parent_turn_id.clone()),
            );
        }
    }
    let mut out = std::collections::BTreeMap::<String, TurnHelperCost>::new();
    for rec in records {
        let Some(aid) = rec.agent_id.as_deref() else {
            continue;
        };
        if aid == agent_id {
            continue;
        }
        let Some(turn_id) = root_turn_under(agent_id, aid, &lineage) else {
            continue;
        };
        let entry = out.entry(turn_id).or_default();
        entry.helper_tokens_in = entry.helper_tokens_in.saturating_add(rec.tokens_in);
        entry.helper_tokens_out = entry.helper_tokens_out.saturating_add(rec.tokens_out);
        entry.helper_turns = entry.helper_turns.saturating_add(1);
        if let Some(cost) = rec.cost_usd {
            *entry.helper_cost_usd.get_or_insert(0.0) += cost;
        }
    }
    out
}

/// Sums an agent's own turns plus all descendant helper turns per UTC day over the last 7 days
/// (issue 903).
pub fn daily_agent_cost(
    agent_id: &str,
    records: &[Used],
    extra_lineage: &std::collections::BTreeMap<String, (Option<String>, Option<String>)>,
    now_ms: i64,
) -> Value {
    let mut lineage = extra_lineage.clone();
    for rec in records {
        if let Some(aid) = rec.agent_id.as_deref()
            && !lineage.contains_key(aid)
            && rec.parent_agent_id.is_some()
        {
            lineage.insert(
                aid.to_owned(),
                (rec.parent_agent_id.clone(), rec.parent_turn_id.clone()),
            );
        }
    }
    #[derive(Default)]
    struct Bucket {
        own_turns: u64,
        own_tokens_in: u64,
        own_tokens_out: u64,
        own_cost_usd: Option<f64>,
        helper_turns: u64,
        helper_tokens_in: u64,
        helper_tokens_out: u64,
        helper_cost_usd: Option<f64>,
    }
    let bucket_json = |b: &Bucket| {
        let total_cost = match (b.own_cost_usd, b.helper_cost_usd) {
            (None, None) => None,
            (a, c) => Some(a.unwrap_or(0.0) + c.unwrap_or(0.0)),
        };
        json!({
            "own_turns": b.own_turns,
            "own_tokens_in": b.own_tokens_in,
            "own_tokens_out": b.own_tokens_out,
            "own_cost_usd": b.own_cost_usd,
            "helper_turns": b.helper_turns,
            "helper_tokens_in": b.helper_tokens_in,
            "helper_tokens_out": b.helper_tokens_out,
            "helper_cost_usd": b.helper_cost_usd,
            "total_tokens_in": b.own_tokens_in.saturating_add(b.helper_tokens_in),
            "total_tokens_out": b.own_tokens_out.saturating_add(b.helper_tokens_out),
            "total_cost_usd": total_cost,
        })
    };

    let day_ms: i64 = 24 * 60 * 60 * 1_000;
    let since_24h = now_ms - day_ms;
    let since_7d = now_ms - KEPT_FOR_MS;
    let mut last_24h = Bucket::default();
    let mut by_day = std::collections::BTreeMap::<i64, Bucket>::new();

    for rec in records {
        if rec.at_ms < since_7d {
            continue;
        }
        let Some(aid) = rec.agent_id.as_deref() else {
            continue;
        };
        let is_own = aid == agent_id;
        let is_helper = !is_own && is_descendant_of(agent_id, aid, &lineage);
        if !is_own && !is_helper {
            continue;
        }
        let day_index = rec.at_ms.div_euclid(day_ms);
        let apply = |b: &mut Bucket| {
            if is_own {
                b.own_turns = b.own_turns.saturating_add(1);
                b.own_tokens_in = b.own_tokens_in.saturating_add(rec.tokens_in);
                b.own_tokens_out = b.own_tokens_out.saturating_add(rec.tokens_out);
                if let Some(c) = rec.cost_usd {
                    *b.own_cost_usd.get_or_insert(0.0) += c;
                }
            } else {
                b.helper_turns = b.helper_turns.saturating_add(1);
                b.helper_tokens_in = b.helper_tokens_in.saturating_add(rec.tokens_in);
                b.helper_tokens_out = b.helper_tokens_out.saturating_add(rec.tokens_out);
                if let Some(c) = rec.cost_usd {
                    *b.helper_cost_usd.get_or_insert(0.0) += c;
                }
            }
        };
        if rec.at_ms >= since_24h {
            apply(&mut last_24h);
        }
        apply(by_day.entry(day_index).or_default());
    }

    let days: Vec<Value> = by_day
        .into_iter()
        .rev()
        .map(|(day_index, bucket)| {
            let day_start_ms = day_index.saturating_mul(day_ms);
            let mut val = bucket_json(&bucket);
            val["day_start_ms"] = json!(day_start_ms);
            val
        })
        .collect();

    json!({
        "agent_id": agent_id,
        "last_24h": bucket_json(&last_24h),
        "days": days,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_nested_helper_costs_onto_parent_turn_and_daily_summary() {
        let now = 1_800_000_000_000_i64;
        let records = vec![
            Used {
                tool: "claude".into(),
                at_ms: now - 10_000,
                tokens_in: 1_000,
                tokens_out: 200,
                cost_usd: Some(0.05),
                providers: Vec::new(),
                agent_id: Some("parent".into()),
                turn_id: Some("trace-1".into()),
                parent_agent_id: None,
                parent_turn_id: None,
            },
            Used {
                tool: "claude".into(),
                at_ms: now - 5_000,
                tokens_in: 500,
                tokens_out: 100,
                cost_usd: Some(0.02),
                providers: Vec::new(),
                agent_id: Some("helper-1".into()),
                turn_id: Some("h1-t1".into()),
                parent_agent_id: Some("parent".into()),
                parent_turn_id: Some("trace-1".into()),
            },
            Used {
                tool: "claude".into(),
                at_ms: now - 2_000,
                tokens_in: 300,
                tokens_out: 50,
                cost_usd: Some(0.01),
                providers: Vec::new(),
                agent_id: Some("grandchild".into()),
                turn_id: Some("gc-t1".into()),
                parent_agent_id: Some("helper-1".into()),
                parent_turn_id: Some("h1-t1".into()),
            },
        ];
        let empty = std::collections::BTreeMap::new();
        let rolled = helper_costs_for_agent("parent", &records, &empty);
        let t1 = rolled.get("trace-1").expect("trace-1 rollup");
        assert_eq!(t1.helper_tokens_in, 800);
        assert_eq!(t1.helper_tokens_out, 150);
        assert_eq!(t1.helper_turns, 2);
        assert!((t1.helper_cost_usd.unwrap() - 0.03).abs() < 1e-9);

        let daily = daily_agent_cost("parent", &records, &empty, now);
        assert_eq!(daily["last_24h"]["own_tokens_in"], 1_000);
        assert_eq!(daily["last_24h"]["helper_tokens_in"], 800);
        assert_eq!(daily["last_24h"]["total_tokens_in"], 1_800);
        assert!((daily["last_24h"]["total_cost_usd"].as_f64().unwrap() - 0.08).abs() < 1e-9);
    }
}
