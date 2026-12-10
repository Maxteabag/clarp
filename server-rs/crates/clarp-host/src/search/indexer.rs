use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use clarp_actor::conversation::{Page, Versioned, Which};
use clarp_kernel::conversation::{Entry, Notice};
use clarp_speech::markup;
use clarp_store_sqlite::search::{Mark, Row, SearchError};
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::edge::App;
use crate::fleet::Member;
use crate::wire;

use super::{
    BREATH, BUSY_AFTER, EVERY, MAX_INDEXED_TEXT_BYTES, PACE, PAGE, SLOW_EVERY, SLOW_READ,
};

pub(super) struct Indexer {
    app: App,
    /// Where each agent the index holds stands, as the index has it.
    marks: HashMap<String, Mark>,
    /// The index's marks are to be read again (at the start, and after it began anew).
    reread: bool,
    /// The agents whose changes are to be read, and from when.
    due: BTreeMap<String, Instant>,
    /// When each agent's changes were last read.
    read_at: HashMap<String, Instant>,
    /// The agents the index holds nothing of yet: their newest page is read first, as history.
    unread: HashSet<String>,
    /// The agents whose history could not be read: tried again after their next change.
    stalled: HashSet<String>,
    /// The roster changed since the index was last looked over: many changes, one look.
    roster_changed: bool,
    /// When the last page of history was read.
    paced_from: Option<Instant>,
    /// When each agent with history to read was first found working.
    busy_since: HashMap<String, Instant>,
    /// When each working agent's last page was read, or its minute skipped.
    slow_at: HashMap<String, Instant>,
    /// How long each agent's last page of history took to read.
    took: HashMap<String, Duration>,
    /// [`BUSY_AFTER`] and [`SLOW_EVERY`], or what the Host's tests set.
    busy_after: Duration,
    slow_every: Duration,
    /// Whether the one-time background legacy `auto_vacuum` migration check has run this boot.
    legacy_vacuum_checked: bool,
}

/// What history is to be read: an agent's page now (and whether it works, so is read at the
/// slow rate), and when one is next due otherwise.
#[derive(Default)]
struct Next {
    now: Option<(String, bool)>,
    later: Option<Instant>,
}

/// A wait the Host's tests shorten (`CLARP_SEARCH_BUSY_MS`, `CLARP_SEARCH_SLOW_MS`); no owner's
/// setting.
fn waited(name: &str, otherwise: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|said| said.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(otherwise, Duration::from_millis)
}

impl Indexer {
    pub(super) fn new(app: App) -> Self {
        Self {
            app,
            marks: HashMap::new(),
            reread: true,
            due: BTreeMap::new(),
            read_at: HashMap::new(),
            unread: HashSet::new(),
            stalled: HashSet::new(),
            roster_changed: true,
            paced_from: None,
            busy_since: HashMap::new(),
            slow_at: HashMap::new(),
            took: HashMap::new(),
            busy_after: waited("CLARP_SEARCH_BUSY_MS", BUSY_AFTER),
            slow_every: waited("CLARP_SEARCH_SLOW_MS", SLOW_EVERY),
            legacy_vacuum_checked: false,
        }
    }

    pub(super) async fn keep(mut self, mut events: broadcast::Receiver<Arc<crate::hub::Published>>) {
        loop {
            if self.reread {
                match self.app.search.marks().await {
                    Ok(marks) => {
                        self.marks = marks;
                        self.reread = false;
                        self.roster_changed = true;
                    }
                    Err(why) => self.failed(&why),
                }
            }
            // What the hub said meanwhile, without waiting.
            loop {
                match events.try_recv() {
                    Ok(event) => self.heard(&event.json),
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Lagged(_)) => self.roster_changed = true,
                    Err(broadcast::error::TryRecvError::Closed) => return,
                }
            }
            if !self.reread && std::mem::take(&mut self.roster_changed) {
                self.sweep().await;
            }
            if !self.reread && !self.legacy_vacuum_checked {
                self.legacy_vacuum_checked = true;
                match self.app.search.migrate_legacy_auto_vacuum().await {
                    Ok(true) => {
                        eprintln!("clarp-host: search.db migrated to incremental auto_vacuum");
                    }
                    Ok(false) => {}
                    Err(why) => self.failed(&why),
                }
            }
            let now = Instant::now();
            let ready = self
                .due
                .iter()
                .find(|(_, at)| **at <= now)
                .map(|(agent, _)| agent.clone());
            if let (Some(agent_id), false) = (ready, self.reread) {
                self.due.remove(&agent_id);
                self.read_at.insert(agent_id.clone(), Instant::now());
                self.changes(&agent_id).await;
                tokio::time::sleep(BREATH).await;
                continue;
            }
            // History, one page, when the last is far enough behind.
            let paced = self.paced_from.map(|from| from + PACE);
            let next = if self.reread {
                Next::default()
            } else {
                self.next_history(now)
            };
            if paced.is_none_or(|at| at <= now)
                && let Some((agent_id, working)) = next.now.clone()
            {
                if working {
                    self.slow_at.insert(agent_id.clone(), now);
                }
                self.paced_from = Some(Instant::now());
                self.history(&agent_id).await;
                continue;
            }
            // Nothing to do now: wait for the hub, the next change that is due, or the pace.
            let wake = self
                .due
                .values()
                .copied()
                // The pace, where history is to be read now; one that works and is not due
                // yet is read when it rests (its turn's end wakes this) or at its minute.
                .chain(paced.filter(|_| next.now.is_some()))
                .chain(next.later)
                .chain(self.reread.then(|| now + PACE * 4))
                .min();
            let heard = match wake {
                Some(at) => tokio::select! {
                    heard = events.recv() => Some(heard),
                    () = tokio::time::sleep_until(at.max(now)) => None,
                },
                None => Some(events.recv().await),
            };
            match heard {
                Some(Ok(event)) => self.heard(&event.json),
                // What was missed is found by looking every agent over.
                Some(Err(broadcast::error::RecvError::Lagged(_))) => self.roster_changed = true,
                Some(Err(broadcast::error::RecvError::Closed)) => return,
                None => {}
            }
        }
    }

    /// The index answered with an error. One that says it began anew has everything read
    /// again; any other is told and the work it was for waits for the agent's next change.
    fn failed(&mut self, why: &SearchError) {
        if matches!(why, SearchError::Broken(_)) {
            self.marks.clear();
            self.unread.clear();
            self.stalled.clear();
            self.busy_since.clear();
            self.slow_at.clear();
            self.took.clear();
            self.reread = true;
        } else {
            eprintln!("clarp-host: search index: {why}");
        }
    }

    /// An event of the hub: a conversation that changed is read again, no sooner than
    /// [`EVERY`] after its last read; a change of the roster has the index looked over. Every
    /// event wakes the indexer, so an agent that stood busy has its history read once a turn's
    /// end (which changes its conversation) has been told.
    fn heard(&mut self, event: &str) {
        if event.contains("\"type\":\"transcript-updated\"") {
            #[derive(serde::Deserialize)]
            struct TranscriptEvent<'a> {
                #[serde(borrow)]
                agent_id: Option<&'a str>,
            }
            if let Ok(parsed) = serde_json::from_str::<TranscriptEvent<'_>>(event)
                && let Some(agent_id) = parsed.agent_id
            {
                self.stalled.remove(agent_id);
                self.mark_due(agent_id.to_owned());
            }
        } else if event.contains("\"type\":\"agent-roster\"") {
            self.roster_changed = true;
        }
    }

    fn mark_due(&mut self, agent_id: String) {
        let at = self
            .read_at
            .get(&agent_id)
            .map_or_else(Instant::now, |read| *read + EVERY);
        self.due.entry(agent_id).or_insert(at);
    }

    /// The agent of this id, while it is in the fleet, here, and eligible for indexing.
    fn here(&self, agent_id: &str) -> Option<Arc<Member>> {
        let directory = self.app.fleet.directory();
        directory
            .anyone(agent_id)
            .filter(|member| is_indexable(member))
            .cloned()
    }

    /// The next agent whose history is read: one the index holds nothing of first. One that
    /// rests now (no turn running, nothing that could run waiting) at once; one that works only
    /// once it has worked [`BUSY_AFTER`], and then once each [`SLOW_EVERY`], its minute skipped
    /// where its last page took longer than [`SLOW_READ`] to read.
    fn next_history(&mut self, now: Instant) -> Next {
        let older = self
            .marks
            .iter()
            .filter(|(_, mark)| !mark.complete)
            .map(|(agent, _)| agent);
        let wanted: Vec<String> = self
            .unread
            .iter()
            .chain(older)
            .filter(|agent| !self.stalled.contains(*agent))
            .cloned()
            .collect();
        if wanted.is_empty() {
            return Next::default();
        }
        let directory = self.app.fleet.directory();
        let mut next = Next::default();
        let mut rests = None;
        let mut works = None;
        for agent in wanted {
            // One that is gone or no longer indexable is taken out of the index by the read.
            let Some(member) = directory
                .anyone(agent.as_str())
                .filter(|member| is_indexable(member))
            else {
                rests.get_or_insert(agent);
                continue;
            };
            if resting(member) {
                self.busy_since.remove(&agent);
                rests.get_or_insert(agent);
                continue;
            }
            let since = *self.busy_since.entry(agent.clone()).or_insert(now);
            let mut due = since + self.busy_after;
            if let Some(last) = self.slow_at.get(&agent) {
                due = due.max(*last + self.slow_every);
            }
            if due <= now && self.took.get(&agent).is_some_and(|took| *took > SLOW_READ) {
                // Its last page was slow: this minute is passed over.
                self.took.remove(&agent);
                self.slow_at.insert(agent.clone(), now);
                due = now + self.slow_every;
            }
            if due <= now {
                works.get_or_insert(agent);
            } else {
                next.later = Some(next.later.map_or(due, |later| later.min(due)));
            }
        }
        next.now = rests
            .map(|agent| (agent, false))
            .or(works.map(|agent| (agent, true)));
        next
    }

    /// Looks the index over against the fleet: an agent that is gone or moved away leaves it,
    /// one it holds nothing of is to be read, and one whose conversation is newer than what
    /// the index holds of it is read.
    async fn sweep(&mut self) {
        let directory = self.app.fleet.directory();
        let present: Vec<(String, u64)> = directory
            .members
            .iter()
            .filter(|member| is_indexable(member))
            .map(|member| {
                (
                    member.record.agent_id.clone(),
                    member.agent.view().status.head_revision,
                )
            })
            .collect();
        let here: HashSet<&str> = present.iter().map(|(id, _)| id.as_str()).collect();
        let gone: Vec<String> = self
            .marks
            .keys()
            .filter(|agent_id| !here.contains(agent_id.as_str()))
            .cloned()
            .collect();
        self.unread
            .retain(|agent_id| here.contains(agent_id.as_str()));
        // Purge removed, janitor, and archived ephemeral helper agents in bounded chunks, each
        // chunk committed as one SQLite transaction so upgrade cleanups do not trigger per-agent
        // FTS5 merges and WAL checkpoints or starve live searches.
        const PURGE_CHUNK: usize = 16;
        for (chunk_idx, chunk) in gone.chunks(PURGE_CHUNK).enumerate() {
            if !self.forget_chunk(chunk).await && self.reread {
                return;
            }
            if (chunk_idx + 1) * PURGE_CHUNK < gone.len() {
                tokio::time::sleep(BREATH).await;
            }
        }
        for (agent_id, head) in present {
            match self.marks.get(&agent_id) {
                None => {
                    self.unread.insert(agent_id);
                }
                Some(mark) if mark.revision < head => self.mark_due(agent_id),
                Some(_) => {}
            }
        }
    }

    /// Answers whether all agents in `agent_ids` are out of the index now.
    async fn forget_chunk(&mut self, agent_ids: &[String]) -> bool {
        if agent_ids.is_empty() {
            return true;
        }
        match self.app.search.forget_many(agent_ids.to_vec()).await {
            Ok(()) => {
                for agent_id in agent_ids {
                    self.marks.remove(agent_id);
                    self.due.remove(agent_id);
                    self.read_at.remove(agent_id);
                    self.stalled.remove(agent_id);
                    self.done_with_history(agent_id);
                }
                true
            }
            Err(why) => {
                self.failed(&why);
                false
            }
        }
    }

    /// Answers whether the agent is out of the index now.
    async fn forget(&mut self, agent_id: &str) -> bool {
        match self.app.search.forget(agent_id).await {
            Ok(()) => {
                self.marks.remove(agent_id);
                self.due.remove(agent_id);
                self.read_at.remove(agent_id);
                self.stalled.remove(agent_id);
                self.done_with_history(agent_id);
                true
            }
            Err(why) => {
                self.failed(&why);
                false
            }
        }
    }

    /// Reads what changed in an agent's conversation since the index last read it. An agent
    /// the index holds nothing of is left to the history, read while it rests; one whose
    /// conversation began again is forgotten, and read anew the same way.
    async fn changes(&mut self, agent_id: &str) {
        let Some(member) = self.here(agent_id) else {
            if self.marks.contains_key(agent_id) {
                let _ = self.forget(agent_id).await;
            }
            self.unread.remove(agent_id);
            return;
        };
        let which = which(&member);
        loop {
            let Some(mark) = self.marks.get(agent_id).cloned() else {
                self.unread.insert(agent_id.to_string());
                return;
            };
            let page = match member.agent.after(mark.revision, PAGE, which).await {
                Ok(page) => page,
                Err(why) => {
                    eprintln!("clarp-host: search index: {agent_id}: {}", why.0);
                    return;
                }
            };
            // The conversation began again: what the index held of it is gone.
            if page.begins_after != mark.begins_after || mark.revision > page.head_revision {
                if self.forget(agent_id).await {
                    self.unread.insert(agent_id.to_string());
                }
                return;
            }
            let more = page.has_more && page.latest_revision > mark.revision;
            let next = Mark {
                revision: page.latest_revision.max(mark.revision),
                ..mark
            };
            if !self.keep_page(agent_id, &page, next).await || !more {
                return;
            }
        }
    }

    /// One page of an agent's history: its newest page when the index holds nothing of it,
    /// else the page before the oldest row read.
    async fn history(&mut self, agent_id: &str) {
        let Some(member) = self.here(agent_id) else {
            self.unread.remove(agent_id);
            if self.marks.contains_key(agent_id) && !self.forget(agent_id).await {
                self.stalled.insert(agent_id.to_string());
            }
            return;
        };
        let which = which(&member);
        let mark = self.marks.get(agent_id).cloned();
        let started = Instant::now();
        let (page, mark) = match mark {
            None => match member.agent.tail(PAGE, which).await {
                Ok(page) => {
                    let mark = Mark {
                        revision: page.latest_revision,
                        begins_after: page.begins_after,
                        ..Mark::default()
                    };
                    (page, mark)
                }
                Err(why) => return self.stall(agent_id, &why.0),
            },
            Some(mark) => {
                let Some(older_than) = mark.older_than.clone() else {
                    return self.stall(agent_id, "nothing read to go back from");
                };
                match member.agent.before(older_than, PAGE, which).await {
                    Ok(Some(page)) => (page, mark),
                    // A row the conversation no longer has: it began again, and is read anew.
                    Ok(None) => {
                        if self.forget(agent_id).await {
                            self.unread.insert(agent_id.to_string());
                        }
                        return;
                    }
                    Err(why) => return self.stall(agent_id, &why.0),
                }
            }
        };
        self.took.insert(agent_id.to_string(), started.elapsed());
        let older_than = page
            .entries
            .first()
            .map(|row| row.entry.id().to_string())
            .or(mark.older_than.clone());
        let next = Mark {
            complete: !page.has_more || page.entries.is_empty(),
            older_than,
            ..mark
        };
        let complete = next.complete;
        if self.keep_page(agent_id, &page, next).await {
            self.unread.remove(agent_id);
            if complete {
                self.done_with_history(agent_id);
            }
        }
    }

    /// An agent whose history is all read, or gone: nothing of it is waited for.
    fn done_with_history(&mut self, agent_id: &str) {
        self.busy_since.remove(agent_id);
        self.slow_at.remove(agent_id);
        self.took.remove(agent_id);
    }

    /// History that could not be read is tried again after the agent's next change.
    fn stall(&mut self, agent_id: &str, why: &str) {
        eprintln!("clarp-host: search index: {agent_id}: {why}");
        self.stalled.insert(agent_id.to_string());
    }

    async fn keep_page(&mut self, agent_id: &str, page: &Page, mark: Mark) -> bool {
        let rows: Vec<Row> = page.entries.iter().filter_map(kept).collect();
        if rows.is_empty() && self.marks.get(agent_id) == Some(&mark) {
            return true;
        }
        match self.app.search.apply(agent_id, rows, mark.clone()).await {
            Ok(()) => {
                self.marks.insert(agent_id.to_string(), mark);
                true
            }
            Err(why) => {
                if !matches!(why, SearchError::Broken(_)) {
                    self.stalled.insert(agent_id.to_string());
                }
                self.failed(&why);
                false
            }
        }
    }
}

/// Whether an agent's conversation is indexed and searched in `search.db`.
///
/// Built-in/custom maintenance janitors and archived ephemeral helper agents are skipped so
/// short-lived automation logs never bloat `search.db`. Active helpers and archived primary
/// conversations remain searchable.
pub(super) fn is_indexable(member: &Member) -> bool {
    if member.record.is_janitor {
        return false;
    }
    if member.record.archived_at_ms.is_some() && member.record.is_helper_chat() {
        return false;
    }
    member.agent.view().status.moved.is_none()
}

/// Caps a single indexed message body at [`MAX_INDEXED_TEXT_BYTES`] on a valid UTF-8 boundary
/// so gigantic pasted logs or tool dumps never bloat `search.db`'s FTS5 inverted index.
pub(super) fn cap_indexed_text(mut text: String) -> String {
    if text.len() <= MAX_INDEXED_TEXT_BYTES {
        return text;
    }
    let mut end = MAX_INDEXED_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Whether an agent rests: no turn of it runs, and nothing waits that could run. What a Stop
/// holds (its queue paused) runs nothing until someone speaks to the agent again, which may be
/// never: such an agent rests.
fn resting(member: &Member) -> bool {
    let view = member.agent.view();
    view.status.live.is_none() && (view.status.waiting.is_empty() || view.status.paused)
}

/// The rows an agent's chat shows, as `/log` reads them for an app.
fn which(member: &Member) -> Which {
    Which::chat(true).of_helper(member.record.is_helper_chat())
}

/// A row as it is kept: what a person or an agent said (the user's messages, the agent's
/// replies and notes, and such rows brought from another Host), as `/log` shows it. Other rows
/// (tool cards, the Host's notices) are kept with no words, which takes an earlier version out.
/// A reply still being written is not kept: it is read again when it has settled.
fn kept(version: &Versioned) -> Option<Row> {
    if version.live {
        return None;
    }
    let automation_kind = version.entry.automation_kind();
    let (role, text, ts_ms) = match &version.entry {
        Entry::Message(message) if automation_kind.is_empty() => (
            "user".to_string(),
            markup::strip_hidden_blocks(&message.text),
            version.ts_ms,
        ),
        Entry::Reply(reply) if automation_kind.is_empty() => (
            "assistant".to_string(),
            markup::strip_hidden_blocks(&reply.text),
            version.ts_ms,
        ),
        Entry::Note(note) => ("assistant".to_string(), note.text.clone(), version.ts_ms),
        Entry::Tool(_) => ("assistant".to_string(), String::new(), version.ts_ms),
        Entry::Notice(notice) if notice.code == Notice::TRANSIT => {
            ("system".to_string(), String::new(), version.ts_ms)
        }
        Entry::Notice(notice)
            if matches!(notice.code.as_str(), Notice::TURN_FAILED | Notice::SYSTEM) =>
        {
            ("assistant".to_string(), notice.text.clone(), version.ts_ms)
        }
        Entry::Notice(_) | Entry::TurnEnd(_) | Entry::Commentary(_) => {
            ("assistant".to_string(), String::new(), version.ts_ms)
        }
        _ => {
            let row = wire::row(version);
            let role = row["role"].as_str().unwrap_or_default().to_string();
            let kind = row["kind"].as_str().unwrap_or_default();
            let said = matches!(role.as_str(), "user" | "assistant")
                && matches!(kind, "" | clarp_kernel::coordination::NOTE_KIND);
            let text = if said {
                row["text"].as_str().unwrap_or_default().to_string()
            } else {
                String::new()
            };
            let ts_ms = row["timestamp"]
                .as_str()
                .and_then(wire::from_iso)
                .unwrap_or(version.ts_ms);
            (role, text, ts_ms)
        }
    };
    Some(Row {
        row_id: version.entry.id().to_string(),
        role,
        ts_ms,
        revision: version.revision,
        text: cap_indexed_text(text),
    })
}

