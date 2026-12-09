//! Pure janitor schedule, trigger-id, route-target, and runner sleep-budget decisions.

/// Fallback interval (1 day) used when a schedule expression cannot be read.
pub const DEFAULT_INTERVAL_SECS: i64 = 86_400;

/// Maximum sleep duration of the janitor runner when nothing is due sooner (120 seconds).
pub const IDLE_CAP_MS: u64 = 120_000;

/// Sleep cap when the label-auditor janitor is active (15 seconds).
pub const LABEL_AUDITOR_CAP_MS: u64 = 15_000;

/// Minimum sleep duration floor for the runner loop (50 ms).
pub const MIN_SLEEP_MS: u64 = 50;

/// Below this configured check interval, the runner stays on its explicit fast test cadence.
pub const FAST_CADENCE_THRESHOLD_MS: u64 = 2_000;

/// Bounds for `GET /janitors/<session>/runs?limit=N`.
pub const RUNS_LIMIT_MIN: i128 = 1;
pub const RUNS_LIMIT_MAX: i128 = 100;

/// Bounds for `GET /janitor-triggers/preview?count=N`.
pub const PREVIEW_COUNT_MIN: i128 = 1;
pub const PREVIEW_COUNT_MAX: i128 = 10;

/// Clamps a parsed runs `limit` query parameter into `1..=100`.
pub fn clamp_runs_limit(raw: i128, fallback: i64) -> i64 {
    i64::try_from(raw.clamp(RUNS_LIMIT_MIN, RUNS_LIMIT_MAX)).unwrap_or(fallback)
}

/// Clamps a parsed schedule preview `count` query parameter into `1..=10`.
pub fn clamp_preview_count(raw: i128, fallback: i64) -> i64 {
    i64::try_from(raw.clamp(PREVIEW_COUNT_MIN, PREVIEW_COUNT_MAX)).unwrap_or(fallback)
}

/// Parsed sub-route under `/janitor-runs/{*rest}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRouteTarget<'a> {
    Context(&'a str),
    Activity(&'a str),
}

/// Splits `<run_id>/context` or `<run_id>/activity` for `/janitor-runs/*`.
pub fn parse_run_route(rest: &str) -> Option<RunRouteTarget<'_>> {
    match rest.split_once('/')? {
        (run_id, "context") => Some(RunRouteTarget::Context(run_id)),
        (run_id, "activity") => Some(RunRouteTarget::Activity(run_id)),
        _ => None,
    }
}

/// Parsed versioned trigger identifier (`<trigger_id>@<version>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedTrigger<'a> {
    pub trigger_id: &'a str,
    pub version: i64,
}

/// Parses a versioned trigger identifier such as `agent-work-completed@1`.
pub fn parse_versioned_trigger(raw: &str) -> Option<VersionedTrigger<'_>> {
    let (trigger_id, version_str) = raw.rsplit_once('@')?;
    if trigger_id.is_empty()
        || version_str.is_empty()
        || !version_str.chars().all(|sign| sign.is_ascii_digit())
    {
        return None;
    }
    let version = version_str.parse::<i64>().ok()?;
    (version >= 1).then_some(VersionedTrigger {
        trigger_id,
        version,
    })
}

/// Pure snapshot of armed deadlines used to compute the janitor runner's next sleep duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerScheduleSnapshot {
    pub checked_every_ms: u64,
    pub now_ms: i64,
    pub has_visitable_bindings: bool,
    pub has_in_flight_scheduled_run: bool,
    /// `Some(ts_ms)` for triggers with a known next run timestamp, or `None` when due/unarmed.
    pub scheduled_deadlines_ms: Vec<Option<i64>>,
    pub has_audio_bookkeeper: bool,
    pub has_label_auditor: bool,
    pub quota_due_ms: Option<i64>,
}

/// Computes the runner's next sleep duration in milliseconds from armed deadlines so an idle Host
/// sleeps up to [`IDLE_CAP_MS`] while honoring fast test cadences and active keepers.
pub fn compute_runner_wait_ms(snapshot: &RunnerScheduleSnapshot) -> u64 {
    let every_ms = snapshot.checked_every_ms.max(MIN_SLEEP_MS);
    if snapshot.checked_every_ms < FAST_CADENCE_THRESHOLD_MS {
        return every_ms;
    }
    if snapshot.has_visitable_bindings {
        return every_ms;
    }
    if snapshot.has_in_flight_scheduled_run {
        return every_ms;
    }

    let mut wait = IDLE_CAP_MS;
    for next_at in &snapshot.scheduled_deadlines_ms {
        match next_at {
            Some(at) => {
                let rem_ms = u64::try_from((*at - snapshot.now_ms).max(0)).unwrap_or(0);
                wait = wait.min(rem_ms.max(MIN_SLEEP_MS));
            }
            None => {
                wait = wait.min(every_ms);
            }
        }
    }
    if snapshot.has_audio_bookkeeper {
        wait = wait.min(every_ms);
    }
    if snapshot.has_label_auditor {
        wait = wait.min(LABEL_AUDITOR_CAP_MS);
    }
    if let Some(at) = snapshot.quota_due_ms {
        let rem_ms = u64::try_from((at - snapshot.now_ms).max(0)).unwrap_or(0);
        wait = wait.min(rem_ms.max(every_ms));
    }
    wait.max(MIN_SLEEP_MS)
}
