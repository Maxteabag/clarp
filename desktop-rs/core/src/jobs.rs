//! Active background jobs per agent, fed by `GET /background-jobs` and the
//! `background-job-updated` SSE event. Port of
//! the C++ client's `BackgroundJobTracker`: only queued and running jobs are
//! kept, because the roster shows what is still running, not history.

use std::collections::HashMap;

use serde_json::Value;

use crate::json::{self, Object};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobCounts {
    pub total: i32,
    pub sub_agents: i32,
}

#[derive(Debug, Default, Clone)]
pub struct JobTracker {
    active: HashMap<String, Object>,
    loaded: bool,
}

pub fn is_active_status(status: &str) -> bool {
    matches!(status, "queued" | "running")
}

pub fn is_sub_agent(job: &Object) -> bool {
    job.get("kind").and_then(Value::as_str) == Some("sub-agent")
}

impl JobTracker {
    /// False until the first list arrives; callers then fall back to the
    /// snapshot's `background_jobs` counts.
    pub fn loaded(&self) -> bool {
        self.loaded
    }

    /// A full `/background-jobs` response replaces everything known so far.
    /// Returns true when the tracker changed (always on the first list).
    pub fn apply_list(&mut self, response: &Object) -> bool {
        let jobs = response.get("jobs").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let next: HashMap<String, Object> = jobs
            .iter()
            .filter_map(Value::as_object)
            .filter(|job| job.get("status").and_then(Value::as_str).is_some_and(is_active_status))
            .filter_map(|job| {
                let id = job.get("job_id").and_then(Value::as_str).unwrap_or_default();
                (!id.is_empty()).then(|| (id.to_owned(), job.clone()))
            })
            .collect();
        let changed = !self.loaded || next != self.active;
        self.active = next;
        self.loaded = true;
        changed
    }

    /// Returns true when the event changed the active set.
    pub fn apply_event(&mut self, event: &Object) -> bool {
        let job_ref = event.get("job").and_then(Value::as_object).filter(|j| !j.is_empty()).unwrap_or(event);
        let job_id = job_ref
            .get("job_id")
            .and_then(Value::as_str)
            .or_else(|| event.get("job_id").and_then(Value::as_str))
            .unwrap_or_default();
        if job_id.is_empty() {
            return false;
        }
        let existing = self.active.get(job_id);
        let updated_at = json::integer(job_ref, "updated_at");
        // Events can be replayed after a reconnect; never let an older update
        // resurrect or rewind a job the tracker already knows more recently.
        if existing.is_some_and(|e| updated_at < json::integer(e, "updated_at")) {
            return false;
        }
        let status = job_ref
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| event.get("status").and_then(Value::as_str))
            .unwrap_or_default();
        if is_active_status(status) {
            let mut job = job_ref.clone();
            if !job.contains_key("status")
                && let Some(status_val) = event.get("status")
            {
                job.insert("status".into(), status_val.clone());
            }
            if existing == Some(&job) {
                return false;
            }
            self.active.insert(job_id.to_owned(), job);
            true
        } else {
            self.active.remove(job_id).is_some()
        }
    }

    /// Returns true when something was known before.
    pub fn clear(&mut self) -> bool {
        let had = self.loaded || !self.active.is_empty();
        self.active.clear();
        self.loaded = false;
        had
    }

    /// Jobs owned by `agent_id`, or ownerless jobs for `session`; oldest first.
    pub fn active_jobs(&self, agent_id: &str, session: &str) -> Vec<&Object> {
        let mut jobs: Vec<&Object> = self
            .active
            .values()
            .filter(|job| {
                let owner = job.get("agent_id").and_then(Value::as_str).unwrap_or_default();
                (!agent_id.is_empty() && owner == agent_id)
                    || (owner.is_empty()
                        && !session.is_empty()
                        && job.get("session").and_then(Value::as_str) == Some(session))
            })
            .collect();
        jobs.sort_by(|a, b| {
            fn job_id(o: &Object) -> &str {
                o.get("job_id").and_then(Value::as_str).unwrap_or_default()
            }
            json::integer(a, "started_at")
                .cmp(&json::integer(b, "started_at"))
                .then_with(|| job_id(a).cmp(job_id(b)))
        });
        jobs
    }

    pub fn counts_by_agent(&self) -> HashMap<String, JobCounts> {
        let mut counts: HashMap<String, JobCounts> = HashMap::new();
        for job in self.active.values() {
            let owner = job.get("agent_id").and_then(Value::as_str).unwrap_or_default();
            if owner.is_empty() {
                continue;
            }
            let entry = match counts.get_mut(owner) {
                Some(entry) => entry,
                None => counts.entry(owner.to_owned()).or_default(),
            };
            entry.total += 1;
            if is_sub_agent(job) {
                entry.sub_agents += 1;
            }
        }
        counts
    }
}

fn metadata_number(metadata: &Object, key: &str) -> Option<f64> {
    match metadata.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Progress in 0..=1 for a job's progress bar, or -1 when unknown: an
/// explicit `progress` fraction, else `completed`/`current` over `total`,
/// else `progress_percent`.
pub fn job_progress(job: &Object) -> f64 {
    let Some(metadata) = job.get("metadata").and_then(Value::as_object) else {
        return -1.0;
    };
    if let Some(fraction) = metadata_number(metadata, "progress").filter(|f| *f >= 0.0) {
        return fraction.clamp(0.0, 1.0);
    }
    let completed = metadata_number(metadata, "completed").or_else(|| metadata_number(metadata, "current"));
    let total = metadata_number(metadata, "total").unwrap_or(0.0);
    if let Some(completed) = completed.filter(|c| *c >= 0.0)
        && total > 0.0 {
            return (completed / total).clamp(0.0, 1.0);
        }
    match metadata_number(metadata, "progress_percent").filter(|p| *p >= 0.0) {
        Some(percent) => (percent / 100.0).clamp(0.0, 1.0),
        None => -1.0,
    }
}
