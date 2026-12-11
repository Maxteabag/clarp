//! Row-hash delta tracker for `/agents/snapshot?after_revision=N` and
//! `/background-jobs?after_revision=N` (issue 890).
//!
//! Tracks each row's SHA-256 content digest across observations so every mutation — whether
//! driven by a hub event, background quota read, disk config change, or clock transition —
//! advances a single monotonic revision per list key. Clients passing `after_revision=N` receive
//! only rows whose digest changed after `N` plus IDs removed after `N`, or a `full: true`
//! fallback when `N` is outside the retained history window.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;

use indexmap::IndexMap;
use sha2::{Digest, Sha256};

const MAX_HISTORY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaOutcome {
    /// Incremental delta: only indices in `changed` plus IDs in `removed` need updating.
    Delta {
        revision: u64,
        changed: Vec<usize>,
        removed: Vec<String>,
    },
    /// Caller's `after_revision` is too old, ahead of the Host, or 0: send the full list.
    Full { revision: u64 },
}

struct Row {
    digest: [u8; 32],
    changed_at: u64,
    seen: bool,
}

#[derive(Default)]
struct State {
    revision: u64,
    // Lists usually arrive in exactly the same order. Keep a dense sequence for
    // that case and the ID index for inserts, reorders and removals.
    rows: IndexMap<String, Row>,
    /// History of `(revision, removed_ids)` for the last `MAX_HISTORY` revisions.
    removals: VecDeque<(u64, Vec<String>)>,
    /// Oldest `after_revision` we can still answer incrementally.
    base_revision: u64,
}

impl State {
    fn observe(&mut self, items: &[(&str, [u8; 32])]) -> u64 {
        let next = self.revision.saturating_add(1);
        let mut changed = self.revision == 0;
        let mut removed = Vec::new();
        if self.rows.len() == items.len()
            && self.rows.keys().zip(items).all(|(key, (id, _))| key == id)
        {
            for (row, &(_, digest)) in self.rows.values_mut().zip(items) {
                if row.digest != digest {
                    row.digest = digest;
                    row.changed_at = next;
                    changed = true;
                }
            }
        } else {
            changed |= self.reconcile(items, next, &mut removed);
        }

        if changed {
            self.revision = next;
            // Empty removal batches count towards the retained revision window
            // but need no allocation or scan.
            self.base_revision = next.saturating_sub(MAX_HISTORY as u64).max(1);
            if !removed.is_empty() {
                removed.sort_unstable();
                self.removals.push_back((next, removed));
            }
            while self.removals.front().is_some_and(|(rev, _)| *rev <= self.base_revision) {
                self.removals.pop_front();
            }
        }
        self.revision
    }

    fn reconcile(&mut self, items: &[(&str, [u8; 32])], next: u64, removed: &mut Vec<String>) -> bool {
        let mut changed = false;
        for &(id, digest) in items {
            if let Some(row) = self.rows.get_mut(id) {
                row.seen = true;
                if row.digest != digest {
                    row.digest = digest;
                    row.changed_at = next;
                    changed = true;
                }
            } else {
                self.rows.insert(id.to_owned(), Row { digest, changed_at: next, seen: true });
                changed = true;
            }
        }
        self.rows.retain(|id, row| {
            if std::mem::take(&mut row.seen) {
                true
            } else {
                removed.push(id.clone());
                false
            }
        });
        changed || !removed.is_empty()
    }

    fn diff(&mut self, items: &[(&str, [u8; 32])], after_revision: u64) -> DeltaOutcome {
        let current = self.observe(items);
        if after_revision == 0
            || after_revision < self.base_revision
            || after_revision > current
        {
            return DeltaOutcome::Full { revision: current };
        }
        let mut changed = Vec::new();
        if current > after_revision {
            for (idx, &(id, _)) in items.iter().enumerate() {
                // Changed indices must always be in the caller's order.
                let row = match self.rows.get_index(idx) {
                    Some((key, row)) if key == id => Some(row),
                    _ => self.rows.get(id),
                };
                if row.is_some_and(|row| row.changed_at > after_revision) {
                    changed.push(idx);
                }
            }
        }
        let mut removed_set = BTreeSet::new();
        for (rev, ids) in &self.removals {
            if *rev > after_revision {
                for id in ids {
                    if !self.rows.contains_key(id) {
                        removed_set.insert(id.clone());
                    }
                }
            }
        }
        DeltaOutcome::Delta {
            revision: current,
            changed,
            removed: removed_set.into_iter().collect(),
        }
    }
}

/// Delta log partitioned by list view key (e.g. `(limited, without_archived)`).
#[derive(Default)]
pub struct KeyedDeltaLog {
    states: Mutex<BTreeMap<String, State>>,
}

impl KeyedDeltaLog {
    pub fn observe(&self, key: &str, items: &[(&str, [u8; 32])]) -> u64 {
        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.get_mut(key) {
            Some(state) => state.observe(items),
            None => guard.entry(key.to_owned()).or_default().observe(items),
        }
    }

    pub fn diff(&self, key: &str, items: &[(&str, [u8; 32])], after_revision: u64) -> DeltaOutcome {
        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.get_mut(key) {
            Some(state) => state.diff(items, after_revision),
            None => guard.entry(key.to_owned()).or_default().diff(items, after_revision),
        }
    }
}

/// Computes a deterministic SHA-256 digest of a serialized row.
pub fn digest_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// Hash a sequence of typed rows without copying their IDs or retaining a
/// separate serialization buffer per row. A failed serializer may already
/// have written a prefix. Preserve the previous empty-digest fallback.
pub(crate) fn row_digests<T: serde::Serialize>(
    rows: &[T],
    id: impl Fn(&T) -> &str,
) -> Vec<(&str, [u8; 32])> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut bytes = Vec::with_capacity(2048);
    rows.iter()
        .map(|row| {
            bytes.clear();
            if serde_json::to_writer(&mut bytes, row).is_err() {
                bytes.clear();
            }
            (id(row), digest_bytes(&bytes))
        })
        .collect()
}

/// Computes a SHA-256 digest of a JSON job row, ignoring clock-derived fields (`elapsed_ms`,
/// `heartbeat_age_ms`) so ticks alone do not produce spurious delta rows.
pub fn digest_job_value(value: &serde_json::Value) -> [u8; 32] {
    // Borrow the job and its potentially large metadata. Only the two scalar
    // clocks at the top level are transient. Nested fields remain meaningful.
    struct StableJob<'a>(&'a serde_json::Value);

    impl serde::Serialize for StableJob<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let Some(object) = self.0.as_object() else {
                return self.0.serialize(serializer);
            };
            let mut map = serializer.serialize_map(None)?;
            for (name, field) in object {
                if !matches!(name.as_str(), "elapsed_ms" | "heartbeat_age_ms") {
                    map.serialize_entry(name, field)?;
                }
            }
            map.end()
        }
    }

    let mut hash = Sha256::new();
    if serde_json::to_writer(&mut hash, &StableJob(value)).is_err() {
        return digest_bytes(&[]);
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_digest_matches_ordered_serialization_even_after_partial_failure() {
        #[derive(serde::Serialize)]
        struct Entry {
            id: String,
            name: String,
            nested: BTreeMap<(u8, u8), u64>,
        }
        let entry = |id: &str, name: &str| Entry {
            id: id.to_owned(),
            name: name.to_owned(),
            nested: BTreeMap::new(),
        };
        let mut invalid = entry("invalid", "partially written");
        invalid.nested.insert((1, 2), 7);
        let rows = [
            entry("a", &"ä".repeat(4096)),
            invalid,
            entry("b", "short \\\"quoted\\\" value"),
            entry("a", "same ID in the input, later version"),
        ];
        let actual = row_digests(&rows, |row| &row.id);
        assert!(serde_json::to_vec(&rows[1]).is_err());
        assert_eq!(actual.len(), rows.len());
        for (row, (key, digest)) in rows.iter().zip(actual) {
            assert!(std::ptr::eq(row.id.as_str(), key));
            assert_eq!(digest, digest_bytes(&serde_json::to_vec(row).unwrap_or_default()));
        }
        assert!(row_digests(&rows[..0], |row| &row.id).is_empty());
    }

    #[test]
    fn job_clock_filter_is_shallow_and_does_not_mutate_the_response() {
        let mut job = serde_json::json!({
            "job_id": "a", "elapsed_ms": 1, "heartbeat_age_ms": 2,
            "metadata": {"elapsed_ms": 5}, "worker_freshness": "fresh"
        });
        let digest = digest_job_value(&job);
        assert_eq!(job["elapsed_ms"], 1);
        job["elapsed_ms"] = 2.into();
        job["heartbeat_age_ms"] = 3.into();
        assert_eq!(digest_job_value(&job), digest);
        job["worker_freshness"] = "stale".into();
        assert_ne!(digest_job_value(&job), digest);
        job["worker_freshness"] = "fresh".into();
        job["metadata"]["elapsed_ms"] = 6.into();
        assert_ne!(digest_job_value(&job), digest);
    }

    #[test]
    fn deltas_keep_input_order_and_reinserted_ids_do_not_leave_tombstones() {
        let log = KeyedDeltaLog::default();
        let a = [7; 32];
        let b = [9; 32];
        assert_eq!(log.observe("all", &[("x", a), ("b", a), ("a", b)]), 1);
        assert_eq!(log.observe("limited", &[("a", a)]), 1);
        assert_eq!(log.observe("all", &[("a", b), ("x", a), ("b", a)]), 1);
        assert_eq!(log.observe("all", &[("b", a)]), 2);
        assert_eq!(
            log.diff("all", &[("x", a), ("b", b), ("c", a)], 1),
            DeltaOutcome::Delta {
                revision: 3,
                changed: vec![0, 1, 2],
                removed: vec!["a".into()],
            }
        );
        assert_eq!(
            log.diff("all", &[("c", a), ("x", a), ("b", a)], 3),
            DeltaOutcome::Delta { revision: 4, changed: vec![2], removed: vec![] }
        );
        assert_eq!(
            log.diff("limited", &[("a", a)], 1),
            DeltaOutcome::Delta { revision: 1, changed: vec![], removed: vec![] }
        );
    }

    #[test]
    fn revision_window_counts_changes_even_without_removals() {
        let log = KeyedDeltaLog::default();
        log.observe("a", &[("x", [0; 32]), ("gone", [0; 32])]);
        for i in 1..=MAX_HISTORY {
            log.observe("a", &[("x", [i as u8; 32])]);
        }
        let revision = MAX_HISTORY as u64 + 1;
        assert_eq!(
            log.diff("a", &[("x", [0; 32])], 1),
            DeltaOutcome::Delta { revision, changed: vec![0], removed: vec!["gone".into()] }
        );
        assert_eq!(
            log.diff("a", &[("x", [1; 32])], 1),
            DeltaOutcome::Full { revision: revision + 1 }
        );
        assert_eq!(
            log.diff("a", &[("x", [1; 32])], 2),
            DeltaOutcome::Delta { revision: revision + 1, changed: vec![0], removed: vec![] }
        );
    }

    #[test]
    fn delta_tracks_changes_removals_and_fallback() {
        let log = KeyedDeltaLog::default();
        let a1 = digest_bytes(b"a-v1");
        let b1 = digest_bytes(b"b-v1");
        let r1 = log.observe("default", &[("a", a1), ("b", b1)]);
        assert_eq!(r1, 1);

        // No change keeps the same revision and yields an empty delta.
        assert_eq!(
            log.diff("default", &[("a", a1), ("b", b1)], r1),
            DeltaOutcome::Delta {
                revision: 1,
                changed: vec![],
                removed: vec![],
            }
        );

        // Mutate `b` and remove `a`, add `c`.
        let b2 = digest_bytes(b"b-v2");
        let c1 = digest_bytes(b"c-v1");
        assert_eq!(
            log.diff("default", &[("b", b2), ("c", c1)], r1),
            DeltaOutcome::Delta {
                revision: 2,
                changed: vec![0, 1],
                removed: vec!["a".to_owned()],
            }
        );

        // Invalid / future / zero revision falls back to Full.
        assert_eq!(
            log.diff("default", &[("b", b2), ("c", c1)], 0),
            DeltaOutcome::Full { revision: 2 }
        );
        assert_eq!(
            log.diff("default", &[("b", b2), ("c", c1)], 999),
            DeltaOutcome::Full { revision: 2 }
        );
    }
}
