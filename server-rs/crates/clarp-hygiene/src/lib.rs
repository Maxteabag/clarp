//! Pure storage hygiene domain logic: retention constants, filename classifiers,
//! deterministic prune planners, dormant-log eligibility/prioritization, and
//! serializable sweep/dry-run report types.
//!
//! Zero `clarp-host`, `axum`, or `tokio` dependencies so hygiene policy tests compile
//! and run in milliseconds.

pub mod policy;
pub mod report;

pub use policy::{
    ACTIVE_GRACE, ActiveSubAgentsSnapshot, DORMANT_LOG_BLOATED_WAL_BYTES,
    DORMANT_LOG_MAX_PER_SWEEP, DORMANT_LOG_MIN_BYTES, DORMANT_LOG_TIME_BUDGET,
    DormantClassification, DormantLogCandidate, HEARD_MAX_AGE, HEARD_MAX_BYTES, HeardClipItem,
    HeardTempItem, INITIAL_DELAY, PrunePlan, SUB_AGENT_NO_EXIT_SESSION_GRACE,
    SUB_AGENT_RAW_WORKER_GRACE, SUB_AGENT_SUFFIXES, SUB_AGENTS_MAX_AGE, SUB_AGENTS_MAX_GROUPS,
    SWEEP_EVERY, SubAgentGroupInput, TEMP_STALE_AGE, UploadStagingItem, classify_dormant_log,
    is_heard_clip, is_heard_temp, is_upload_staging_temp, plan_dormant_logs, plan_heard_prune,
    plan_sub_agent_prune, plan_upload_staging_prune, should_record_compaction,
    split_sub_agent_file,
};
pub use report::{
    DormantLogSweepStats, DryRunHygieneReport, PruneStats, SharedDbHygieneReport,
    format_dormant_summary, format_prune_summary,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
