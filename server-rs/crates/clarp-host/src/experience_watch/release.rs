//! An opted-in check job needs a live check step before it can hold a release.
//!
//! Pure step classification and hold evaluation live in [`clarp_experience::classifiers`].

pub(super) use clarp_experience::ReleaseStep as Step;
use clarp_experience::{classify_release_step, evaluate_release_hold, is_release_job_eligible};
use clarp_kernel::jobs::{Job, JobStatus};
use jiff::tz::TimeZone;

use super::{book::Seen, clock, settings::Settings};
use crate::process;

pub(super) fn step(args: &[String]) -> Option<Step> {
    classify_release_step(args)
}

pub(super) fn collect(seen: &mut Seen, settings: &Settings, job: &Job, now: i64) {
    if !is_release_job_eligible(
        job.status == JobStatus::Running,
        &job.kind,
        job.started_at_ms,
        settings,
        now,
    ) {
        return;
    }
    match process::worker_commands(&job.worker, step) {
        Some(commands) => observe(seen, settings, job, &commands, now, &TimeZone::system()),
        None => seen.missing("release", &job.id),
    }
}

pub(super) fn observe(
    seen: &mut Seen,
    settings: &Settings,
    job: &Job,
    commands: &[(Step, i64)],
    now: i64,
    zone: &TimeZone,
) {
    evaluate_release_hold(
        seen,
        settings,
        &job.id,
        job.status == JobStatus::Running,
        &job.kind,
        job.started_at_ms,
        commands,
        now,
        |ms| clock(ms, zone),
    );
}
