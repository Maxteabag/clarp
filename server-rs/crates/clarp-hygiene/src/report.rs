//! Sweep statistics, shared-DB hygiene report, dry-run reports, and log summary formatters.

use serde::{Deserialize, Serialize};

use crate::policy::PrunePlan;

/// Counts of files and bytes reclaimed during a hygiene pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneStats {
    pub files: usize,
    pub bytes: u64,
}

impl PruneStats {
    pub fn record_removed(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }

    pub fn is_empty(self) -> bool {
        self.files == 0
    }
}

/// Summary of dormant legacy `log.db` compaction work performed during one hygiene sweep.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DormantLogSweepStats {
    pub compacted: usize,
    pub bytes_reclaimed: u64,
    pub superseded_removed: usize,
    pub consolidated_removed: usize,
    pub migrated_auto_vacuum: usize,
    pub reclaimed_pages: u32,
}

impl DormantLogSweepStats {
    pub fn is_empty(self) -> bool {
        self.compacted == 0
    }

    pub fn record_compacted(
        &mut self,
        bytes_reclaimed: u64,
        superseded_removed: usize,
        consolidated_removed: usize,
        migrated_auto_vacuum: bool,
        reclaimed_pages: u32,
    ) {
        self.compacted += 1;
        self.bytes_reclaimed = self.bytes_reclaimed.saturating_add(bytes_reclaimed);
        self.superseded_removed += superseded_removed;
        self.consolidated_removed += consolidated_removed;
        self.migrated_auto_vacuum += usize::from(migrated_auto_vacuum);
        self.reclaimed_pages = self.reclaimed_pages.saturating_add(reclaimed_pages);
    }
}

/// Summary of which shared Host SQLite databases completed the periodic WAL checkpoint +
/// `PRAGMA shrink_memory` maintenance pass without error.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedDbHygieneReport {
    pub fleet: bool,
    pub gallery: bool,
    pub teams: bool,
    pub playback: bool,
    pub client_events: bool,
    pub search: bool,
}

impl SharedDbHygieneReport {
    pub fn all_ok(self) -> bool {
        self.fleet
            && self.gallery
            && self.teams
            && self.playback
            && self.client_events
            && self.search
    }
}

/// Serializable dry-run report summarizing what a hygiene sweep would prune or compact.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DryRunHygieneReport {
    pub heard: PrunePlan,
    pub sub_agents: PrunePlan,
    pub upload_staging: PrunePlan,
    pub dormant_candidates: Vec<(u64, String)>,
}

impl DryRunHygieneReport {
    pub fn total_planned_files(&self) -> usize {
        self.heard.planned_files
            + self.sub_agents.planned_files
            + self.upload_staging.planned_files
    }

    pub fn total_planned_bytes(&self) -> u64 {
        self.heard
            .planned_bytes
            .saturating_add(self.sub_agents.planned_bytes)
            .saturating_add(self.upload_staging.planned_bytes)
    }
}

/// Formats the Host log line when any files were pruned, or `None` when nothing was removed.
pub fn format_prune_summary(
    heard: PruneStats,
    sub_agents: PruneStats,
    uploads: PruneStats,
) -> Option<String> {
    if heard.is_empty() && sub_agents.is_empty() && uploads.is_empty() {
        return None;
    }
    Some(format!(
        "clarp-host: storage hygiene pruned heard={} ({}B) sub-agents={} ({}B) upload-staging={} ({}B)",
        heard.files, heard.bytes, sub_agents.files, sub_agents.bytes, uploads.files, uploads.bytes
    ))
}

/// Formats the Host log line when dormant logs were compacted, or `None` when none ran.
pub fn format_dormant_summary(stats: DormantLogSweepStats) -> Option<String> {
    if stats.is_empty() {
        return None;
    }
    Some(format!(
        "clarp-host: storage hygiene compacted dormant-logs={} reclaimed={}B superseded={} consolidated={} migrated_auto_vacuum={} pages={}",
        stats.compacted,
        stats.bytes_reclaimed,
        stats.superseded_removed,
        stats.consolidated_removed,
        stats.migrated_auto_vacuum,
        stats.reclaimed_pages
    ))
}
