//! Background jobs: the work of an agent that outlives a turn.
//!
//! A job is registered by a worker, a process the agent started and left running: a build, a
//! watcher, a helper. The worker says it is alive, says how far it is, and says how it ended.
//! Whoever looks at the agent sees what runs for it; the agent's goal can wait for a job's end.
//!
//! One job id can have several runs, one after the other. Each run is a **generation**, and
//! what a worker reports is fenced to its own run: the generation it was given, and the process
//! that registered it (its pid and start token). A report from an earlier run, or from another
//! process, changes nothing. That is what makes a job id safe to reuse.
//!
//! This module is the rules and nothing else: [`JobBook::decide`] says what a command does,
//! as a [`JobRecord`] to write, and [`JobBook::apply`] takes a record that was written. The
//! rules are the Python Host's (`server/lib/background_jobs.py`), which the agents' tools and
//! the apps were built against.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value;

mod types;
pub use types::*;
use types::{KIND_MAX, MAX_HEARTBEAT_TIMEOUT_MS, MIN_HEARTBEAT_TIMEOUT_MS, PATH_MAX, RESERVED_PREFIX, TEXT_MAX, TITLE_MAX, clip};

/// The jobs of one agent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JobBook {
    jobs: BTreeMap<String, Arc<Job>>,
    /// The jobs whose silence has been remarked on, until they are heard from again.
    remarked: BTreeSet<String>,
    first_seen: BTreeMap<String, u64>,
    registered: BTreeMap<OriginKey, BTreeSet<(u64, String)>>,
}

// The registration order is stable across replay, even when a registration
// later acquires or changes its native origin.
type OriginKey = (String, String, String);
fn origin_key(metadata: &Value) -> Option<OriginKey> {
    let part = |k: &str| {
        metadata[k]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    Some((
        part("provider")?,
        part("native_session_id")?,
        part("tool_use_id")?,
    ))
}

impl JobBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: &str) -> Option<&Job> {
        self.jobs.get(id).map(Arc::as_ref)
    }

    pub fn jobs(&self) -> impl Iterator<Item = &Job> {
        self.jobs.values().map(Arc::as_ref)
    }

    /// The jobs that run or wait to.
    pub fn active(&self) -> impl Iterator<Item = &Job> {
        self.jobs().filter(|job| job.status.is_active())
    }

    pub fn provider_replacement(&self, job: &Job) -> Option<&str> {
        if !job.provider_owned() {
            return None;
        }
        self.registered
            .get(&origin_key(&job.metadata)?)?
            .first()
            .map(|(_, id)| id.as_str())
    }
    /// Takes a record that is in the log.
    pub fn apply(&mut self, record: &JobRecord) {
        self.apply_owned(record.clone());
    }

    /// Takes an owned record from log replay without cloning its job payload.
    pub fn apply_owned(&mut self, record: JobRecord) {
        let mut job = record.job;
        // A heartbeat that was noted after the record was decided is not undone by it.
        if let Some(known) = self.get(&job.id)
            && known.generation == job.generation
        {
            job.heartbeat_at_ms = job.heartbeat_at_ms.max(known.heartbeat_at_ms);
        }
        if record.note == STALE_NOTE {
            self.remarked.insert(job.id.clone());
        } else if job.status.is_terminal() || !record.note.is_empty() {
            self.remarked.remove(&job.id);
        }
        if !job.provider_owned() {
            let first = *self
                .first_seen
                .entry(job.id.clone())
                .or_insert(job.revision);
            let old = self.get(&job.id).and_then(|j| origin_key(&j.metadata));
            let new = origin_key(&job.metadata);
            if old != new {
                if let Some(key) = old
                    && let Some(candidates) = self.registered.get_mut(&key)
                {
                    candidates.remove(&(first, job.id.clone()));
                    if candidates.is_empty() {
                        self.registered.remove(&key);
                    }
                }
                if let Some(key) = new {
                    self.registered
                        .entry(key)
                        .or_default()
                        .insert((first, job.id.clone()));
                }
            }
        }
        self.jobs.insert(job.id.clone(), Arc::new(job));
    }

    /// Notes a sign of life. It is not written to the log: after a restart every running job
    /// counts as heard from at that moment, see [`JobBook::heard_at`].
    pub fn beat(&mut self, beat: &Beat) {
        if let Some(slot) = self.jobs.get_mut(&beat.id)
            && slot.status.is_active()
        {
            self.remarked.remove(&beat.id);
            let job = Arc::make_mut(slot);
            job.heartbeat_at_ms = Some(beat.at_ms.max(job.heartbeat_at_ms.unwrap_or(0)));
            job.heartbeat_source.clone_from(&beat.source);
            if beat.worker.pid != 0 {
                job.worker.pid = beat.worker.pid;
            }
            if !beat.worker.start_token.is_empty() {
                job.worker.start_token.clone_from(&beat.worker.start_token);
            }
        }
    }

    /// Counts every running job as heard from now. For the moment a Host comes back: what it
    /// did not hear while it was away says nothing about the workers.
    pub fn heard_at(&mut self, now_ms: i64) {
        for slot in self.jobs.values_mut() {
            if slot.status.is_active() && !slot.provider_owned() {
                let job = Arc::make_mut(slot);
                job.heartbeat_at_ms = Some(now_ms.max(job.heartbeat_at_ms.unwrap_or(0)));
            }
        }
    }

    /// Whether this worker and this run speak for the job.
    fn speaks_for(job: &Job, generation: Option<u64>, worker: &Worker) -> bool {
        if generation.is_some_and(|generation| generation != job.generation) {
            return false;
        }
        if job.worker.pid != 0 && worker.pid != job.worker.pid {
            return false;
        }
        job.worker.start_token.is_empty() || worker.start_token == job.worker.start_token
    }

    fn written(job: Job, at_ms: i64, note: &str, timeline: bool) -> JobChange {
        JobChange {
            record: Some(JobRecord {
                job: job.clone(),
                at_ms,
                note: note.to_string(),
                timeline,
            }),
            job: Some(job),
            ..JobChange::default()
        }
    }

    fn unchanged(&self, id: &str) -> JobChange {
        JobChange {
            job: self.get(id).cloned(),
            ..JobChange::default()
        }
    }

    /// Says what a command does, without doing it. `revision` is the number the change gets
    /// if it is one.
    pub fn decide(
        &self,
        command: JobCommand,
        now_ms: i64,
        revision: u64,
    ) -> Result<JobChange, JobRefusal> {
        let target = command.id();
        if target.trim().starts_with(RESERVED_PREFIX) {
            return Err(JobRefusal::ReservedId);
        }
        match command {
            JobCommand::Register {
                queued,
                id,
                kind,
                title,
                detail,
                worker,
                restart_cancelled,
                started_trace_id,
                heartbeat_timeout_ms,
                metadata,
            } => {
                let id = id.trim().to_string();
                let existing = self.get(&id);
                if let Some(job) = existing
                    && job.status == JobStatus::Cancelled
                    && !restart_cancelled
                {
                    // Cancelled stays cancelled until someone says to run it again.
                    return Ok(self.unchanged(&id));
                }
                let worker_changed = existing.is_some_and(|job| {
                    !worker.start_token.is_empty()
                        && !job.worker.start_token.is_empty()
                        && worker.start_token != job.worker.start_token
                });
                // A new run: there was none, or the last one is over, or another process has it.
                let fresh = existing.is_none_or(|job| job.status.is_terminal() || worker_changed);
                let timeout = heartbeat_timeout_ms
                    .unwrap_or(DEFAULT_HEARTBEAT_TIMEOUT_MS)
                    .clamp(MIN_HEARTBEAT_TIMEOUT_MS, MAX_HEARTBEAT_TIMEOUT_MS);
                let mut job = Job {
                    id,
                    kind: clip(&kind, KIND_MAX),
                    title: clip(&title, TITLE_MAX),
                    detail: clip(&detail, TEXT_MAX),
                    status: if queued {
                        JobStatus::Queued
                    } else {
                        JobStatus::Running
                    },
                    generation: 1,
                    revision,
                    started_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    heartbeat_at_ms: Some(now_ms),
                    heartbeat_timeout_ms: timeout,
                    heartbeat_source: "worker_registration".to_string(),
                    worker: worker.clone(),
                    terminal_at_ms: None,
                    terminal_reason: String::new(),
                    cancelled_at_ms: None,
                    progress_text: String::new(),
                    progress_at_ms: None,
                    log_path: String::new(),
                    worker_cwd: String::new(),
                    started_trace_id: clip(&started_trace_id, 200),
                    metadata,
                };
                if let Some(known) = existing {
                    if fresh {
                        job.generation = known.generation + 1;
                    } else {
                        // The same run says again that it is there: what it had, it keeps.
                        job.generation = known.generation;
                        job.status = known.status;
                        job.started_at_ms = known.started_at_ms;
                        job.started_trace_id.clone_from(&known.started_trace_id);
                        job.progress_text.clone_from(&known.progress_text);
                        job.progress_at_ms = known.progress_at_ms;
                        job.log_path.clone_from(&known.log_path);
                        job.worker_cwd.clone_from(&known.worker_cwd);
                        job.heartbeat_source.clone_from(&known.heartbeat_source);
                        if worker.start_token.is_empty() {
                            job.worker = known.worker.clone();
                        }
                    }
                }
                Ok(Self::written(job, now_ms, "", true))
            }
            JobCommand::Start {
                id,
                generation,
                worker,
            } => Ok(self.heard(
                &id,
                generation,
                &worker,
                "worker_start",
                true,
                now_ms,
                revision,
            )),
            JobCommand::Heartbeat {
                id,
                generation,
                worker,
                source,
            } => Ok(self.heard(&id, generation, &worker, &source, false, now_ms, revision)),
            JobCommand::Finish {
                id,
                generation,
                worker,
                failed,
            } => {
                let Some(job) = self.get(&id) else {
                    return Ok(JobChange::default());
                };
                if !Self::speaks_for(job, Some(generation), &worker) {
                    return Ok(JobChange::default());
                }
                if job.status.is_terminal() {
                    return Ok(self.unchanged(&id));
                }
                let mut job = job.clone();
                job.status = if failed.is_some() {
                    JobStatus::Failed
                } else {
                    JobStatus::Succeeded
                };
                job.terminal_at_ms = Some(now_ms);
                job.terminal_reason = clip(failed.as_deref().unwrap_or(""), TEXT_MAX);
                job.updated_at_ms = now_ms;
                job.revision = revision;
                Ok(Self::written(job, now_ms, "", true))
            }
            JobCommand::Cancel {
                id,
                expected_generation,
                reason,
            } => {
                let Some(job) = self.get(&id) else {
                    return Ok(JobChange::default());
                };
                if expected_generation.is_some_and(|expected| expected != job.generation) {
                    return Ok(JobChange {
                        job: Some(job.clone()),
                        generation_mismatch: true,
                        ..JobChange::default()
                    });
                }
                if job.status.is_terminal() {
                    return Ok(self.unchanged(&id));
                }
                let mut job = job.clone();
                job.status = JobStatus::Cancelled;
                job.cancelled_at_ms = Some(now_ms);
                job.terminal_at_ms = Some(now_ms);
                job.terminal_reason = clip(&reason, TEXT_MAX);
                job.updated_at_ms = now_ms;
                job.revision = revision;
                Ok(Self::written(job, now_ms, "", true))
            }
            JobCommand::Progress {
                id,
                generation,
                text,
            } => {
                let Some(job) = self.running(&id, generation) else {
                    return Ok(JobChange::default());
                };
                let text = clip(
                    &text.split_whitespace().collect::<Vec<_>>().join(" "),
                    PROGRESS_MAX,
                );
                let mut job = job.clone();
                job.progress_text.clone_from(&text);
                job.progress_at_ms = Some(now_ms);
                job.updated_at_ms = now_ms;
                job.revision = revision;
                Ok(Self::written(job, now_ms, &text, true))
            }
            JobCommand::SetLog {
                id,
                generation,
                path,
                worker_cwd,
            } => {
                let path = path.trim();
                if !path.starts_with('/') {
                    return Err(JobRefusal::LogPathNotAbsolute(path.to_string()));
                }
                let Some(job) = self.running(&id, generation) else {
                    return Ok(JobChange::default());
                };
                let worker_cwd = worker_cwd.trim();
                let mut job = job.clone();
                job.log_path = clip(path, PATH_MAX);
                job.worker_cwd = if worker_cwd.starts_with('/') {
                    clip(worker_cwd, PATH_MAX)
                } else {
                    String::new()
                };
                Ok(Self::written(job, now_ms, "", false))
            }
            JobCommand::Note { id, note } => {
                let Some(job) = self.get(&id).filter(|job| job.status.is_active()) else {
                    return Ok(JobChange::default());
                };
                let mut job = job.clone();
                job.revision = revision;
                Ok(Self::written(job, now_ms, &clip(&note, PROGRESS_MAX), true))
            }
            JobCommand::Lose { id, reason, note } => {
                let Some(job) = self.get(&id).filter(|job| job.status.is_active()) else {
                    return Ok(self.unchanged(&id));
                };
                let mut job = job.clone();
                job.status = JobStatus::Failed;
                job.terminal_at_ms = Some(now_ms);
                job.terminal_reason = clip(&reason, TEXT_MAX);
                job.updated_at_ms = now_ms;
                job.revision = revision;
                Ok(Self::written(job, now_ms, &clip(&note, PROGRESS_MAX), true))
            }
        }
    }

    /// The job when this is its running or waiting run.
    fn running(&self, id: &str, generation: u64) -> Option<&Job> {
        self.get(id)
            .filter(|job| job.generation == generation && job.status.is_active())
    }

    /// A start or a heartbeat: a sign of life, and for a start that waited, a change.
    #[allow(clippy::too_many_arguments)]
    fn heard(
        &self,
        id: &str,
        generation: Option<u64>,
        worker: &Worker,
        source: &str,
        starts: bool,
        now_ms: i64,
        revision: u64,
    ) -> JobChange {
        let Some(job) = self.get(id) else {
            return JobChange::default();
        };
        if job.status.is_terminal() {
            return self.unchanged(id);
        }
        if !Self::speaks_for(job, generation, worker) {
            return JobChange::default();
        }
        // Never earlier than what is known: two signs in one millisecond are still two.
        let at_ms = now_ms.max(job.heartbeat_at_ms.unwrap_or(job.updated_at_ms) + 1);
        let beat = Beat {
            id: id.to_string(),
            at_ms,
            source: clip(source, 40),
            worker: worker.clone(),
        };
        let mut heard = job.clone();
        heard.heartbeat_at_ms = Some(at_ms);
        heard.heartbeat_source.clone_from(&beat.source);
        if worker.pid != 0 {
            heard.worker.pid = worker.pid;
        }
        if !worker.start_token.is_empty() {
            heard.worker.start_token.clone_from(&worker.start_token);
        }
        if starts && job.status == JobStatus::Queued {
            heard.status = JobStatus::Running;
            heard.updated_at_ms = at_ms;
            heard.revision = revision;
            return Self::written(heard, at_ms, "", true);
        }
        JobChange {
            beat: Some(beat),
            job: Some(heard),
            ..JobChange::default()
        }
    }

    /// What should happen to the jobs nobody is running any more.
    ///
    /// A running job ends as lost for one of three reasons: its last sign of life is older
    /// than its own timeout (`heartbeat_expired`); the process that registered it is gone
    /// (`worker_vanished`), which `alive` says; or nobody is named to ask, and it has been
    /// silent for `lost_after_ms` (`heartbeat_lost`), after a remark at `stale_after_ms`.
    pub fn overdue(
        &self,
        now_ms: i64,
        stale_after_ms: i64,
        lost_after_ms: i64,
        alive: &dyn Fn(&Worker) -> bool,
    ) -> Vec<JobCommand> {
        let mut todo = Vec::new();
        for job in self.jobs() {
            if job.status != JobStatus::Running || job.provider_owned() {
                continue; // one that waits to start is not expected to be heard from
            }
            let silent_ms = now_ms - job.last_sign_ms();
            let expired = silent_ms > job.heartbeat_timeout_ms;
            let named = job.worker.pid != 0 && !job.worker.start_token.is_empty();
            let lose = |reason: &str, note: &str| JobCommand::Lose {
                id: job.id.clone(),
                reason: reason.to_string(),
                note: note.to_string(),
            };
            if named {
                if !alive(&job.worker) {
                    todo.push(lose("worker_vanished", ""));
                } else if expired {
                    todo.push(lose("heartbeat_expired", ""));
                }
            } else if expired {
                // Half a name (a pid without its token, or the other way round) cannot be
                // asked after: the process counts as gone.
                let half_named = job.worker.pid != 0 || !job.worker.start_token.is_empty();
                todo.push(lose(
                    if half_named {
                        "worker_vanished"
                    } else {
                        "heartbeat_expired"
                    },
                    "",
                ));
            } else {
                let grace_ms = lost_after_ms - stale_after_ms;
                match heartbeat_verdict(silent_ms, false, stale_after_ms, grace_ms) {
                    Verdict::Lost => todo.push(lose("heartbeat_lost", LOST_NOTE)),
                    Verdict::Stale if !self.remarked.contains(&job.id) => {
                        todo.push(JobCommand::Note {
                            id: job.id.clone(),
                            note: STALE_NOTE.to_string(),
                        });
                    }
                    Verdict::Stale | Verdict::Keep => {}
                }
            }
        }
        todo
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
