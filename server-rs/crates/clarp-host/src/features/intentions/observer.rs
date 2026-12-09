//! The opt-in out-of-band observer (`intentions.auto_capture`): reads the committed human
//! messages of awake agents as their transcripts move, and captures the ones that ask for work.
//! Never on the `/send` hot path, never a word added to a worker's prompt, and never started
//! unless the feature is registered and auto-capture is on.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clarp_actor::conversation::{Page, Versioned, Which};
use clarp_intentions::model::IngressCapture;
use clarp_intentions::store::capture_batch_at;
use clarp_intentions::text::agent_message_asks_question;
use clarp_kernel::conversation::Entry;
use tokio::sync::mpsc;

use crate::edge::App;
use crate::features::HostEvent;
use crate::fleet::Member;
use crate::hub::PreviewKind;

/// Number of committed rows read per page by the out-of-band intentions observer.
const OBSERVER_PAGE: usize = 64;
/// Maximum recently seen message keys retained by the observer for idempotent dedup.
const OBSERVER_SEEN_MAX: usize = 2_048;

#[derive(Debug, Default)]
struct ObserverCursor {
    revision: u64,
    begins_after: u64,
    last_agent_message_was_question: bool,
}

#[derive(Default)]
struct SeenMessageIds {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenMessageIds {
    fn insert(&mut self, id: String) -> bool {
        if !self.set.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > OBSERVER_SEEN_MAX {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        true
    }
}

/// Computes the highest safe revision to advance the observer cursor to without skipping
/// still-streaming (`live`) replies before they commit to the log.
fn next_cursor_revision(current: u64, page: &Page) -> u64 {
    if let Some(first_live) = page
        .entries
        .iter()
        .filter(|entry| entry.live)
        .map(|entry| entry.revision)
        .min()
    {
        let committed_before_live = page
            .entries
            .iter()
            .filter(|entry| !entry.live && entry.revision < first_live)
            .map(|entry| entry.revision)
            .max()
            .unwrap_or(0);
        current.max(committed_before_live)
    } else {
        current.max(page.latest_revision)
    }
}

/// What the observer is told: an agent whose transcript moved, or that events were missed.
enum Signal {
    Dirty(String),
    Lagged,
}

/// How many signals wait for the observer before further ones are folded into one sweep.
const INBOX: usize = 1_024;

/// The observer's end of the Host's events: [`Inbox::note`] is called from the feature's
/// `on_event` and never blocks; a full inbox turns into a sweep of the awake agents.
pub(super) struct Inbox {
    signals: mpsc::Sender<Signal>,
    overflowed: Arc<AtomicBool>,
}

impl Inbox {
    pub(super) fn note(&self, event: &HostEvent) {
        let signal = match event {
            HostEvent::Published(published) => match published.preview.as_ref() {
                Some(preview)
                    if preview.kind == PreviewKind::TranscriptUpdated
                        && !preview.agent_id.is_empty() =>
                {
                    Signal::Dirty(preview.agent_id.clone())
                }
                _ => return,
            },
            HostEvent::Lagged => Signal::Lagged,
        };
        if self.signals.try_send(signal).is_err() {
            self.overflowed.store(true, Ordering::Relaxed);
        }
    }
}

/// Starts the out-of-band intentions observer task: committed human messages of awake agents
/// are classified off the async runtime and captured into `items.json`.
pub(super) fn start(app: &App) -> Inbox {
    let started_ms = app.clock.now_ms();
    let (signals, inbox) = mpsc::channel(INBOX);
    let overflowed = Arc::new(AtomicBool::new(false));
    let observer = Observer::new(app.clone(), started_ms);
    tokio::spawn(observer.run(inbox, overflowed.clone()));
    Inbox {
        signals,
        overflowed,
    }
}

struct Observer {
    app: App,
    started_ms: i64,
    cursors: HashMap<String, ObserverCursor>,
    seen: SeenMessageIds,
}

impl Observer {
    fn new(app: App, started_ms: i64) -> Self {
        Self {
            app,
            started_ms,
            cursors: HashMap::new(),
            seen: SeenMessageIds::default(),
        }
    }

    async fn run(mut self, mut signals: mpsc::Receiver<Signal>, overflowed: Arc<AtomicBool>) {
        let mut dirty: HashSet<String> = HashSet::new();
        let mut sweep_all = false;
        loop {
            let Some(signal) = signals.recv().await else {
                return;
            };
            Self::note(signal, &mut dirty, &mut sweep_all);
            // Coalesce any immediately queued signals before reading conversations.
            while let Ok(signal) = signals.try_recv() {
                Self::note(signal, &mut dirty, &mut sweep_all);
            }
            if overflowed.swap(false, Ordering::Relaxed) {
                sweep_all = true;
            }
            if std::mem::take(&mut sweep_all) {
                self.enqueue_awake_behind(&mut dirty);
            }
            if dirty.is_empty() {
                continue;
            }
            let pending: Vec<String> = dirty.drain().collect();
            let mut captures: Vec<IngressCapture> = Vec::new();
            for agent_id in pending {
                self.observe_agent(&agent_id, &mut captures).await;
            }
            if !captures.is_empty() {
                let root = super::root(&self.app);
                let _ =
                    tokio::task::spawn_blocking(move || capture_batch_at(&root, &captures)).await;
            }
        }
    }

    fn note(signal: Signal, dirty: &mut HashSet<String>, sweep_all: &mut bool) {
        match signal {
            Signal::Dirty(agent_id) => {
                dirty.insert(agent_id);
            }
            Signal::Lagged => *sweep_all = true,
        }
    }

    /// After missed events, marks only already-awake non-dormant agents whose head moved
    /// past our cursor. Never wakes dormant or archived agents.
    fn enqueue_awake_behind(&self, dirty: &mut HashSet<String>) {
        let directory = self.app.fleet.directory();
        for member in &directory.members {
            if member.record.deleted_at_ms.is_some()
                || member.record.archived_at_ms.is_some()
                || member.record.is_janitor
                || member.record.is_oracle_internal
                || member.agent.is_dormant()
            {
                continue;
            }
            let view = member.agent.view();
            if view.status.moved.is_some() {
                continue;
            }
            let head = view.status.head_revision;
            if head > 0
                && self
                    .cursors
                    .get(&member.record.agent_id)
                    .is_none_or(|cursor| cursor.revision < head)
            {
                dirty.insert(member.record.agent_id.clone());
            }
        }
    }

    async fn observe_agent(&mut self, agent_id: &str, captures: &mut Vec<IngressCapture>) {
        let member = {
            let directory = self.app.fleet.directory();
            directory.anyone(agent_id).cloned()
        };
        let Some(member) = member else {
            self.cursors.remove(agent_id);
            return;
        };
        if member.record.deleted_at_ms.is_some()
            || member.record.archived_at_ms.is_some()
            || member.record.is_janitor
            || member.record.is_oracle_internal
            || member.agent.is_dormant()
            || member.agent.view().status.moved.is_some()
        {
            return;
        }

        let which = Which::WithoutAutomatedOrCoordination;
        let mut cursor = match self.cursors.remove(agent_id) {
            Some(existing) => existing,
            None => {
                let Ok(page) = member.agent.tail(OBSERVER_PAGE, which).await else {
                    return;
                };
                let mut fresh = ObserverCursor {
                    revision: 0,
                    begins_after: page.begins_after,
                    last_agent_message_was_question: false,
                };
                self.process_entries(&member, &page.entries, &mut fresh, captures);
                fresh.revision = next_cursor_revision(0, &page);
                self.cursors.insert(agent_id.to_string(), fresh);
                return;
            }
        };

        loop {
            let since = cursor.revision;
            let Ok(page) = member.agent.after(since, OBSERVER_PAGE, which).await else {
                break;
            };
            if page.begins_after != cursor.begins_after || since > page.head_revision {
                let Ok(tail_page) = member.agent.tail(OBSERVER_PAGE, which).await else {
                    break;
                };
                cursor = ObserverCursor {
                    revision: 0,
                    begins_after: tail_page.begins_after,
                    last_agent_message_was_question: false,
                };
                self.process_entries(&member, &tail_page.entries, &mut cursor, captures);
                cursor.revision = next_cursor_revision(0, &tail_page);
                break;
            }
            self.process_entries(&member, &page.entries, &mut cursor, captures);
            let next_rev = next_cursor_revision(since, &page);
            cursor.revision = next_rev;
            cursor.begins_after = page.begins_after;
            if !page.has_more || next_rev <= since {
                break;
            }
        }
        self.cursors.insert(agent_id.to_string(), cursor);
    }

    fn process_entries(
        &mut self,
        member: &Member,
        entries: &[Versioned],
        cursor: &mut ObserverCursor,
        captures: &mut Vec<IngressCapture>,
    ) {
        let owner_name = if member.record.persona.is_empty() {
            member.record.session.clone()
        } else {
            member.record.persona.clone()
        };
        for version in entries {
            if version.live {
                continue;
            }
            match &version.entry {
                Entry::Reply(reply) => {
                    cursor.last_agent_message_was_question =
                        agent_message_asks_question(&reply.text);
                }
                Entry::Imported(imported) if imported.row["role"] == "assistant" => {
                    cursor.last_agent_message_was_question = imported.row["text"]
                        .as_str()
                        .is_some_and(agent_message_asks_question);
                }
                Entry::Message(message) => {
                    if version.coordination.is_some()
                        || message.unminted
                        || message.sender.is_some()
                        || !message.origin.is_user_send()
                    {
                        continue;
                    }
                    let message_id = if !message.told_id().is_empty() {
                        message.told_id().to_string()
                    } else {
                        message.id.clone()
                    };
                    let seen_key = format!("{}:{message_id}", member.record.agent_id);
                    if !self.seen.insert(seen_key) {
                        continue;
                    }
                    let last_was_question = cursor.last_agent_message_was_question;
                    cursor.last_agent_message_was_question = false;
                    if version.ts_ms < self.started_ms {
                        continue;
                    }
                    captures.push(IngressCapture {
                        text: message.text.clone(),
                        session: member.record.session.clone(),
                        owner_name: owner_name.clone(),
                        message_id,
                        timestamp_ms: version.ts_ms,
                        is_human_user: true,
                        last_agent_message_was_question: last_was_question,
                    });
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn seen_message_ids_dedups_and_evicts_oldest_beyond_cap() {
        let mut seen = SeenMessageIds::default();
        assert!(seen.insert("k-0".to_string()));
        assert!(!seen.insert("k-0".to_string()));
        for i in 1..=OBSERVER_SEEN_MAX {
            assert!(seen.insert(format!("k-{i}")));
        }
        assert_eq!(seen.set.len(), OBSERVER_SEEN_MAX);
        assert!(
            seen.insert("k-0".to_string()),
            "oldest entry should have been evicted once cap exceeded"
        );
    }
}
