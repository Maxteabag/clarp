//! Pure experience-watch domain logic: threshold & recipient routing settings, check
//! classifiers (queue/wait/sends/cards/crashes/scroll-flashes/release-holds/skills),
//! backend turn failure windowing, findings-book dedup & lifecycle transitions, and
//! daily/CLI summary formatting.
//!
//! Zero `clarp-host`, `axum`, or `tokio` dependencies so experience policy tests compile
//! and run in milliseconds.

pub mod backends;
pub mod book;
pub mod classifiers;
pub mod settings;

pub use backends::{
    BACKEND_FAILURES_KIND, BACKEND_KEPT_MOST, BACKEND_KEPT_MS, Ended, How, REASON_CHARS,
    evaluate_backend_findings, fold_ended_turns, short_reason,
};
pub use book::{
    Book, DAY_MS, DETAIL_CHARS, HOUR_MS, Key, MAX_CLEARED, MAX_DELIVERY_ATTEMPTS, Notice, Owed,
    Row, Seen, agent_label, format_text_report, is_device_kind, is_retold_kind,
};
pub use classifiers::{
    APP_CRASH_KINDS, AgentCheckInput, CrashSignal, FLASH_OPEN_MS, PendingCardInput, QueueWaitRow,
    RECENT_MS, ReadWaitRow, RelaunchStats, ReleaseStep, SCROLL_FLASH_KINDS, SENDER,
    ScrollFlashSummary, classify_release_step, crash_event_count, evaluate_agent_checks,
    evaluate_app_crashes, evaluate_open_cards, evaluate_release_hold, evaluate_scroll_flashes,
    evaluate_sends, evaluate_unhealthy_skills, is_counted_scroll_flash, is_known_platform,
    is_release_job_eligible,
};
pub use settings::{
    ExperienceSettings, parse_duration_ms, parse_recipient_address, stalled_after_ms_from_minutes,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
