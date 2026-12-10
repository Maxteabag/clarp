//! Bounded background disk retention hygiene for Host data directories.
//!
//! Pure retention rules, filename classifiers, prune planners, dormant-log eligibility, and
//! report types live in [`clarp_hygiene`]; this module provides the thin filesystem, SQLite,
//! fleet-directory, and Tokio background loop adapters.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

pub use clarp_hygiene::{
    DORMANT_LOG_MAX_PER_SWEEP, DORMANT_LOG_MIN_BYTES, DORMANT_LOG_TIME_BUDGET,
    DormantLogSweepStats, HEARD_MAX_AGE, HEARD_MAX_BYTES, PruneStats, SUB_AGENTS_MAX_AGE,
    SUB_AGENTS_MAX_GROUPS, SharedDbHygieneReport,
};
use clarp_hygiene::{
    ActiveSubAgentsSnapshot, DORMANT_LOG_BLOATED_WAL_BYTES, INITIAL_DELAY, SWEEP_EVERY,
    format_dormant_summary, format_prune_summary,
};

use crate::agent::AgentHandle;
use crate::edge::App;
use crate::fleet::Directory;

mod dormant_logs;
mod prune;
#[cfg(test)]
mod tests;

pub use dormant_logs::compact_dormant_logs;
pub use prune::{prune_heard, prune_sub_agents, prune_upload_staging};

/// Snapshot of running vs dormant agents gathered from the Host's in-memory fleet directory
/// before running a blocking dormant `log.db` compaction sweep.
#[derive(Default)]
pub struct DormantLogTargets {
    /// Agent IDs currently running, opening, or holding live/queued work — strictly skipped.
    pub active_agent_ids: HashSet<String>,
    /// Handles for known agents so compaction acquires each handle's maintenance barrier and
    /// re-verifies dormancy immediately before writing, without waking any dormant agent.
    pub handles: HashMap<String, AgentHandle>,
}

impl DormantLogTargets {
    pub fn from_directory(directory: &Directory) -> Self {
        let mut targets = Self::default();
        for member in directory.members.iter().chain(&directory.janitors) {
            let id = member.record.agent_id.clone();
            let view = member.agent.view();
            let active = !member.agent.is_dormant()
                || view.broken.as_deref() == Some(crate::agent::OPENING)
                || view.status.live.is_some()
                || !view.status.waiting.is_empty()
                || view.status.queue_depth > 0;
            if active {
                targets.active_agent_ids.insert(id.clone());
            }
            targets.handles.insert(id, member.agent.clone());
        }
        targets
    }
}

/// Snapshot of active helper sessions and running background sub-agent/worker names gathered
/// from the Host's in-memory fleet directory before a blocking filesystem sweep.
#[derive(Debug, Default)]
pub struct ActiveSubAgents {
    pub active_sessions: HashSet<String>,
    pub active_names: HashSet<String>,
}

impl ActiveSubAgents {
    pub fn from_directory(directory: &Directory) -> Self {
        let mut active = Self::default();
        for member in directory.members.iter().chain(&directory.janitors) {
            if member.record.archived_at_ms.is_none() && member.record.deleted_at_ms.is_none() {
                active.active_sessions.insert(member.record.session.clone());
            }
            for job in &member.agent.view().jobs {
                if job.status.is_active() {
                    if let Some(name) = job.id.strip_prefix("sub-agent-")
                        && !name.is_empty()
                    {
                        active.active_names.insert(name.to_owned());
                    }
                    if !job.detail.is_empty() {
                        active.active_names.insert(job.detail.clone());
                        active.active_sessions.insert(job.detail.clone());
                    }
                    if let Some(stem) = Path::new(&job.log_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.strip_suffix(".log"))
                        && !stem.is_empty()
                    {
                        active.active_names.insert(stem.to_owned());
                    }
                }
            }
        }
        active
    }

    pub(super) fn to_snapshot(&self) -> ActiveSubAgentsSnapshot {
        ActiveSubAgentsSnapshot {
            active_sessions: self.active_sessions.clone(),
            active_names: self.active_names.clone(),
        }
    }
}

/// Runs non-blocking WAL truncation checkpointing, bounded incremental vacuum, and
/// `PRAGMA shrink_memory` across the Host's shared SQLite databases through their owning
/// writers (never opening competing connections or stalling active readers/writers).
pub async fn maintain_shared_databases(app: &App) -> SharedDbHygieneReport {
    let teams = app.teams.clone();
    let teams_ok = tokio::task::spawn_blocking(move || teams.maintain())
        .await
        .ok()
        .is_some_and(|res| res.is_ok());
    SharedDbHygieneReport {
        fleet: app.fleet.maintain().await.is_ok(),
        gallery: app.gallery.maintain().await.is_ok(),
        teams: teams_ok,
        playback: app.audio.maintain_playback().await.is_ok(),
        client_events: app.client_events.maintain().await.is_ok(),
        search: app.search.maintain().await.is_ok(),
    }
}

/// Starts the off-boot + daily storage hygiene task.
pub fn run(app: &App) {
    let app = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(INITIAL_DELAY).await;
        loop {
            let data_dir = app.config.data_dir.clone();
            let ears = app.ears.clone();
            let codecs = (app.config.engine == "sqlite")
                .then(|| clarp_codec::standard_set(&app.config.codec))
                .flatten();
            let directory = app.fleet.directory();
            let active = ActiveSubAgents::from_directory(&directory);
            let dormant_targets = DormantLogTargets::from_directory(&directory);
            drop(directory);
            let swept = tokio::task::spawn_blocking(move || {
                let now = SystemTime::now();
                let heard = prune_heard(&data_dir.join("heard"), now);
                let sub_agents = prune_sub_agents(&data_dir.join("sub-agents"), &active, now);
                let uploads = prune_upload_staging(&data_dir.join("uploads"), now);
                let dormant_logs =
                    codecs
                        .as_ref()
                        .map_or_else(DormantLogSweepStats::default, |codecs| {
                            compact_dormant_logs(
                                &data_dir.join("agents"),
                                &dormant_targets,
                                codecs,
                                now,
                            )
                        });
                ears.forget_old();
                (heard, sub_agents, uploads, dormant_logs)
            })
            .await;
            let _db_report = maintain_shared_databases(&app).await;
            if let Ok((heard, sub_agents, uploads, dormant_logs)) = swept {
                if let Some(line) = format_prune_summary(heard, sub_agents, uploads) {
                    eprintln!("{line}");
                }
                if let Some(line) = format_dormant_summary(dormant_logs) {
                    eprintln!("{line}");
                }
            }
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    });
}
