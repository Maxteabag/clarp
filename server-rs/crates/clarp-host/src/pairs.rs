//! Agent-to-agent pair conversations (`GET /agent-conversations` and
//! `GET /log?session=pair:<low>:<high>`), as documented in `docs/protocol.md` (issue #822).
//!
//! Each pair is grouped by its two participants' stable `agent_id`s in ascending order:
//! `pair:<lower>:<higher>`. Only agent-to-agent exchanges (`Origin::Agent`) are projected;
//! private user chats are never included.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use clarp_actor::conversation::{Versioned, Which};
use clarp_kernel::conversation::Entry;
use clarp_kernel::turn::Origin;
use futures_util::stream::{self, StreamExt as _};
use serde_json::{Value, json};

use crate::agent::PairCacheStamp;
use crate::bound_privacy;
use crate::edge::{ApiError, App, Principal};
use crate::fleet::{AgentRecord, Directory, Member};
use crate::wire;

/// Maximum rows scanned per participant log when opening a single pair conversation.
const PAIR_SCAN_LIMIT: usize = 2_000;
/// Maximum rows scanned per active agent during the fleet-wide `GET /agent-conversations` list.
const PAIR_LIST_SCAN_LIMIT: usize = 200;
/// Bounded concurrency for `GET /agent-conversations` scans so large fleets never stampede.
const PAIR_LIST_CONCURRENCY: usize = 8;

/// Parses `pair:<first>:<second>` into its two non-empty, distinct agent IDs, canonicalized
/// as `(low, high)` where `low < high`.
pub(crate) fn parse_pair_session(session: &str) -> Option<(String, String)> {
    let rest = session.strip_prefix("pair:")?;
    let (a, b) = rest.split_once(':')?;
    if a.is_empty() || b.is_empty() || b.contains(':') || a == b {
        return None;
    }
    if a < b {
        Some((a.to_string(), b.to_string()))
    } else {
        Some((b.to_string(), a.to_string()))
    }
}

pub(crate) fn canonical_pair_id(a: &str, b: &str) -> (String, String, String) {
    if a <= b {
        (format!("pair:{a}:{b}"), a.to_string(), b.to_string())
    } else {
        (format!("pair:{b}:{a}"), b.to_string(), a.to_string())
    }
}

#[derive(Clone, Copy)]
enum PairRowKind {
    /// Delivered prompt from `other_agent_id` into `owner_agent_id`'s conversation.
    Sent,
    /// Recipient `owner_agent_id`'s answer to `other_agent_id`.
    PrivateReply,
}

#[derive(Clone)]
struct ProjectedRow {
    version: Versioned,
    /// Agent whose log owns this row (the recipient for `Sent`, the author for `PrivateReply`).
    owner_agent_id: String,
    /// The other participant in the pair.
    other_agent_id: String,
    kind: PairRowKind,
    pair_revision: u64,
}

type RowBatch = Arc<Vec<ProjectedRow>>;

struct CachedAgentPairs {
    stamp: PairCacheStamp,
    rows: RowBatch,
}

struct LookupOutcome {
    hits: Vec<RowBatch>,
    misses: Vec<(Arc<Member>, Option<PairCacheStamp>)>,
}

/// Per-agent cache of extracted agent-to-agent pair rows for `GET /agent-conversations`.
///
/// Keyed by each agent's `(conversation_id, head_revision)` stamp so repeated polls never
/// reopen and rescan hundreds of unchanged dormant `log.db` files on the `clarp-heavy` thread.
pub struct PairCache {
    entries: Mutex<HashMap<String, CachedAgentPairs>>,
    refresh_lock: tokio::sync::Mutex<()>,
    empty: RowBatch,
}

impl Default for PairCache {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            refresh_lock: tokio::sync::Mutex::new(()),
            empty: Arc::new(Vec::new()),
        }
    }
}

impl PairCache {
    fn lookup_all(&self, eligible: &[Arc<Member>]) -> LookupOutcome {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let mut hits = Vec::with_capacity(eligible.len());
        let mut misses = Vec::new();
        for member in eligible {
            let stamp = member.agent.pair_cache_stamp(&member.record.conversation_id);
            if let Some(ref current) = stamp
                && let Some(cached) = guard.get(&member.record.agent_id)
                && cached.stamp == *current
            {
                if !cached.rows.is_empty() {
                    hits.push(Arc::clone(&cached.rows));
                }
                continue;
            }
            misses.push((Arc::clone(member), stamp));
        }
        if misses.is_empty() && guard.len() > eligible.len() {
            let keep: HashSet<&str> = eligible
                .iter()
                .map(|m| m.record.agent_id.as_str())
                .collect();
            guard.retain(|id, _| keep.contains(id.as_str()));
        }
        LookupOutcome { hits, misses }
    }

    async fn collect_rows(&self, eligible: &[Arc<Member>]) -> Vec<RowBatch> {
        let outcome = self.lookup_all(eligible);
        if outcome.misses.is_empty() {
            return outcome.hits;
        }

        // Coalesce concurrent cold/stale refreshes so multiple clients polling at once
        // never stampede `clarp-heavy` with duplicate fleet-wide SQLite scans.
        let _refresh_guard = self.refresh_lock.lock().await;
        let LookupOutcome { mut hits, misses } = self.lookup_all(eligible);
        if misses.is_empty() {
            return hits;
        }

        let empty = Arc::clone(&self.empty);
        let scanned: Vec<_> = stream::iter(misses.into_iter().map(|(member, stamp_before)| {
            let empty = Arc::clone(&empty);
            async move {
                let page = member
                    .agent
                    .tail_without_waking(PAIR_LIST_SCAN_LIMIT, Which::chat(true))
                    .await;
                let stamp_after = member.agent.pair_cache_stamp(&member.record.conversation_id);
                let cacheable_stamp = match (stamp_before, stamp_after) {
                    (Some(before), Some(after)) if before == after => Some(after),
                    _ => None,
                };
                let rows = page.map(|page| {
                    let extracted = extract_pair_rows(&member.record.agent_id, page.entries, None);
                    if extracted.is_empty() {
                        empty
                    } else {
                        Arc::new(extracted)
                    }
                });
                (member.record.agent_id.clone(), cacheable_stamp, rows)
            }
        }))
        .buffer_unordered(PAIR_LIST_CONCURRENCY)
        .collect()
        .await;

        let keep: HashSet<&str> = eligible
            .iter()
            .map(|m| m.record.agent_id.as_str())
            .collect();
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        for (agent_id, cacheable_stamp, rows) in scanned {
            let Some(rows) = rows else {
                continue;
            };
            if !rows.is_empty() {
                hits.push(Arc::clone(&rows));
            }
            if let Some(stamp) = cacheable_stamp {
                guard.insert(agent_id, CachedAgentPairs { stamp, rows });
            }
        }
        if guard.len() > keep.len() {
            guard.retain(|id, _| keep.contains(id.as_str()));
        }
        hits
    }
}

impl ProjectedRow {
    fn id(&self) -> &str {
        match &self.version.entry {
            Entry::Message(m) => &m.id,
            Entry::Reply(r) => &r.id,
            _ => "",
        }
    }

    fn author_agent_id(&self) -> &str {
        match self.kind {
            PairRowKind::Sent => &self.other_agent_id,
            PairRowKind::PrivateReply => &self.owner_agent_id,
        }
    }

    fn delivery(&self) -> &'static str {
        match self.kind {
            PairRowKind::Sent => "sent",
            PairRowKind::PrivateReply => "private",
        }
    }
}

fn extract_pair_rows(
    owner_agent_id: &str,
    entries: Vec<Versioned>,
    only_other: Option<&str>,
) -> Vec<ProjectedRow> {
    let mut out = Vec::new();
    for version in entries {
        let (other_id, kind) = match &version.entry {
            Entry::Message(message) => {
                let from = message
                    .sender
                    .as_ref()
                    .map(|s| s.agent_id.as_str())
                    .filter(|id| !id.is_empty())
                    .or(match &message.origin {
                        Origin::Agent { agent_id } if !agent_id.is_empty() => {
                            Some(agent_id.as_str())
                        }
                        _ => None,
                    });
                let Some(from) = from else {
                    continue;
                };
                if from == owner_agent_id {
                    continue;
                }
                (from.to_string(), PairRowKind::Sent)
            }
            Entry::Reply(reply) => {
                let Origin::Agent { agent_id } = &reply.origin else {
                    continue;
                };
                if agent_id.is_empty() || agent_id == owner_agent_id {
                    continue;
                }
                (agent_id.clone(), PairRowKind::PrivateReply)
            }
            _ => continue,
        };
        if let Some(target) = only_other
            && other_id != target
        {
            continue;
        }
        out.push(ProjectedRow {
            version,
            owner_agent_id: owner_agent_id.to_string(),
            other_agent_id: other_id,
            kind,
            pair_revision: 0,
        });
    }
    out
}

fn sort_and_number(rows: &mut [ProjectedRow]) {
    rows.sort_by(|a, b| {
        a.version
            .ts_ms
            .cmp(&b.version.ts_ms)
            .then_with(|| a.owner_agent_id.cmp(&b.owner_agent_id))
            .then_with(|| a.version.revision.cmp(&b.version.revision))
            .then_with(|| a.id().cmp(b.id()))
    });
    let mut prev = 0_u64;
    for row in rows.iter_mut() {
        let base = u64::try_from(row.version.ts_ms.max(0))
            .unwrap_or(0)
            .saturating_mul(64);
        let rev = base.max(prev.saturating_add(1));
        row.pair_revision = rev;
        prev = rev;
    }
}

fn find_member<'a>(directory: &'a Directory, agent_id: &str) -> Option<&'a Arc<Member>> {
    directory
        .members
        .iter()
        .chain(directory.janitors.iter())
        .find(|m| m.record.agent_id == agent_id && !m.record.is_oracle_internal)
}

fn agent_identity(directory: &Directory, agent_id: &str) -> (String, String) {
    directory
        .shown_as(agent_id)
        .unwrap_or_else(|| (agent_id.to_string(), String::new()))
}

fn participant_avatar_url(app: &App, record: &AgentRecord, backend: &str) -> String {
    if let Some(digest) = record.avatar.as_deref() {
        let version = clarp_kernel::personas::version(digest);
        return clarp_kernel::portraits::address(
            crate::personas::OF_AGENTS,
            &record.agent_id,
            version,
        );
    }
    if record.avatar_symbol.is_empty() {
        app.faces.of(&record.persona, backend)
    } else {
        String::new()
    }
}

fn participant_row(app: &App, directory: &Directory, agent_id: &str) -> (String, Value) {
    if let Some(member) = find_member(directory, agent_id) {
        let record = &member.record;
        let view = member.agent.view();
        let name = if record.persona.is_empty() {
            record.session.clone()
        } else {
            record.persona.clone()
        };
        let avatar_url = participant_avatar_url(app, record, view.backend);
        (
            name.clone(),
            json!({
                "agent_id": record.agent_id,
                "session": record.session,
                "name": name,
                "avatar_url": avatar_url,
                "archived": record.archived_at_ms.is_some(),
            }),
        )
    } else {
        let (name, session) = agent_identity(directory, agent_id);
        (
            name.clone(),
            json!({
                "agent_id": agent_id,
                "session": session,
                "name": name,
                "avatar_url": "",
                "archived": false,
            }),
        )
    }
}

fn projected_turn_json(row: &ProjectedRow, pair_id: &str, directory: &Directory) -> Value {
    let mut out = wire::row(&row.version);
    out["revision"] = json!(row.pair_revision);
    out["conversation_id"] = json!(pair_id);
    out["delivery"] = json!(row.delivery());

    let (author_name, author_session) = agent_identity(directory, row.author_agent_id());
    out["sender_agent_id"] = json!(row.author_agent_id());
    out["sender_name"] = json!(author_name);
    out["sender_session"] = json!(author_session);

    match row.kind {
        PairRowKind::Sent => {
            let (recip_name, recip_session) = agent_identity(directory, &row.owner_agent_id);
            out["role"] = json!("user");
            out["recipient_agent_id"] = json!(row.owner_agent_id);
            out["recipient_name"] = json!(recip_name);
            out["recipient_session"] = json!(recip_session);
            out["reply_to_agent_id"] = json!("");
            out["reply_to_name"] = json!("");
            out["reply_to_session"] = json!("");
        }
        PairRowKind::PrivateReply => {
            let (other_name, other_session) = agent_identity(directory, &row.other_agent_id);
            out["role"] = json!("assistant");
            out["reply_to_agent_id"] = json!(row.other_agent_id);
            out["reply_to_name"] = json!(other_name);
            out["reply_to_session"] = json!(other_session);
        }
    }

    out
}

/// `GET /agent-conversations`: lists every agent-to-agent pair that has exchanged messages.
pub async fn list(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let reader = bound_privacy::reader_of(&app, Some(&principal), &headers).await?;
    let directory = app.fleet.directory();
    let eligible: Vec<Arc<Member>> = directory
        .members
        .iter()
        .filter(|m| !m.record.is_oracle_internal && m.record.archived_at_ms.is_none())
        .cloned()
        .collect();

    let cached_batches = app.pair_cache.collect_rows(&eligible).await;

    let mut grouped: BTreeMap<(String, String), Vec<ProjectedRow>> = BTreeMap::new();
    for batch in cached_batches {
        for row in batch.iter() {
            if find_member(&directory, &row.other_agent_id).is_none() {
                continue;
            }
            let (_, low, high) = canonical_pair_id(&row.owner_agent_id, &row.other_agent_id);
            grouped.entry((low, high)).or_default().push(row.clone());
        }
    }

    let mut conversations: Vec<(i64, String, Value)> = Vec::with_capacity(grouped.len());
    for ((low, high), mut rows) in grouped {
        if rows.is_empty() {
            continue;
        }
        sort_and_number(&mut rows);
        let pair_id = format!("pair:{low}:{high}");
        let (name_low, part_low) = participant_row(&app, &directory, &low);
        let (name_high, part_high) = participant_row(&app, &directory, &high);
        let title = format!("{name_low} & {name_high}");
        let message_count = rows.len();

        let Some(last) = rows.last() else {
            continue;
        };
        let latest_revision = last.pair_revision;
        let latest_activity = last.version.ts_ms;
        let author_id = last.author_agent_id();
        let author_withheld = find_member(&directory, author_id)
            .is_some_and(|member| !bound_privacy::may_read(&reader, &member.record));
        let (sender_name, _) = agent_identity(&directory, author_id);
        let raw_text = wire::row(&last.version)["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let mut latest_message = json!({
            "message_id": last.id(),
            "text": if author_withheld { String::new() } else { raw_text },
            "timestamp": wire::iso(last.version.ts_ms),
            "sender_agent_id": author_id,
            "sender_name": sender_name,
            "delivery": last.delivery(),
            "revision": latest_revision,
        });
        if author_withheld {
            latest_message["words_withheld"] = json!(true);
        }

        let item = json!({
            "conversation_id": pair_id,
            "agent_ids": [low, high],
            "participants": [part_low, part_high],
            "title": title,
            "message_count": message_count,
            "latest_revision": latest_revision,
            "latest_activity": latest_activity,
            "latest_message": latest_message,
        });
        conversations.push((latest_activity, pair_id, item));
    }

    conversations.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let items: Vec<Value> = conversations.into_iter().map(|(_, _, item)| item).collect();
    Ok(Json(json!({ "conversations": items })))
}

/// `GET /log?session=pair:<low>:<high>`: returns the merged pair log with `after_revision`,
/// `before`, and `limit` support in the ordinary `/log` response shape.
pub(crate) async fn log(
    app: &App,
    low: &str,
    high: &str,
    limit: usize,
    after_revision: Option<u64>,
    before: Option<&str>,
    include_tool_details: bool,
) -> Result<Value, ApiError> {
    let pair_id = format!("pair:{low}:{high}");
    let directory = app.fleet.directory();
    let member_low = find_member(&directory, low).cloned();
    let member_high = find_member(&directory, high).cloned();
    if member_low.is_none() && member_high.is_none() {
        return Ok(json!({
            "conversation_id": pair_id,
            "turns": [],
            "latest_revision": 0,
            "has_more": false,
            "missing": true,
            "replace_required": false,
            "latest_ts": "",
            "cwd": "",
            "file": Value::Null,
            "includes_automated": true,
        }));
    }

    let mut rows = Vec::new();
    if let Some(member) = member_low
        && let Ok(page) = member.agent.tail(PAIR_SCAN_LIMIT, Which::chat(true)).await
    {
        rows.extend(extract_pair_rows(low, page.entries, Some(high)));
    }
    if let Some(member) = member_high
        && let Ok(page) = member.agent.tail(PAIR_SCAN_LIMIT, Which::chat(true)).await
    {
        rows.extend(extract_pair_rows(high, page.entries, Some(low)));
    }
    sort_and_number(&mut rows);

    let total_latest = rows.last().map_or(0, |r| r.pair_revision);
    let (selected, has_more): (&[ProjectedRow], bool) = if let Some(after) = after_revision {
        let start = rows.partition_point(|r| r.pair_revision <= after);
        let rest = &rows[start..];
        let take = rest.len().min(limit);
        (&rest[..take], rest.len() > take)
    } else if let Some(before_id) = before {
        if let Some(pos) = rows.iter().position(|r| r.id() == before_id) {
            let start = pos.saturating_sub(limit);
            (&rows[start..pos], start > 0)
        } else {
            (&[][..], false)
        }
    } else {
        let start = rows.len().saturating_sub(limit);
        (&rows[start..], start > 0)
    };

    let turns: Vec<Value> = selected
        .iter()
        .map(|row| projected_turn_json(row, &pair_id, &directory))
        .collect();
    let latest_revision = selected.last().map_or(total_latest, |r| r.pair_revision);
    let latest_ts = selected
        .last()
        .map(|r| wire::iso(r.version.ts_ms))
        .unwrap_or_default();

    let mut answer = json!({
        "conversation_id": pair_id,
        "turns": turns,
        "latest_revision": latest_revision,
        "has_more": has_more,
        "missing": rows.is_empty(),
        "replace_required": false,
        "latest_ts": latest_ts,
        "cwd": "",
        "file": Value::Null,
        "includes_automated": true,
    });
    if !include_tool_details {
        wire::without_tool_details(&mut answer);
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pair_session_canonicalizes_and_rejects_malformed() {
        assert_eq!(
            parse_pair_session("pair:b-id:a-id"),
            Some(("a-id".into(), "b-id".into()))
        );
        assert_eq!(
            parse_pair_session("pair:a1:a2"),
            Some(("a1".into(), "a2".into()))
        );
        assert_eq!(parse_pair_session("pair:same:same"), None);
        assert_eq!(parse_pair_session("pair::a2"), None);
        assert_eq!(parse_pair_session("pair:a1:"), None);
        assert_eq!(parse_pair_session("pair:a1:a2:a3"), None);
        assert_eq!(parse_pair_session("regular-session"), None);
    }
}
