//! Pure check classifiers: queue/wait/sends, open cards, crashes, scroll flashes, release holds,
//! and managed-skill link health.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::book::Seen;
use crate::settings::ExperienceSettings;

/// Fixed Host sender identity for experience-watch notifications.
pub const SENDER: &str = "experience-watch";
/// Recent observation window for queue/parked rows (24 hours).
pub const RECENT_MS: i64 = 24 * 60 * 60 * 1_000;
/// How long a device's scroll-flash finding stays open after its newest flash (24 hours).
pub const FLASH_OPEN_MS: i64 = 24 * 60 * 60 * 1_000;

/// Platform-specific scroll-flash finding kinds.
pub const SCROLL_FLASH_KINDS: [&str; 4] = [
    "scroll_flash_ios",
    "scroll_flash_android",
    "scroll_flash_desktop",
    "scroll_flash_web",
];

/// Platform-specific app-crash finding kinds.
pub const APP_CRASH_KINDS: [&str; 5] = [
    "app_crash_ios",
    "app_crash_android",
    "app_crash_desktop",
    "app_crash_web",
    "app_crash_unknown",
];

/// Returns `true` for recognized client platform identifiers.
pub fn is_known_platform(value: &str) -> bool {
    matches!(value, "ios" | "android" | "desktop" | "web")
}

/// Whether an app's scroll flash is counted: phone builds (`ios`/`android`) count only from
/// released numeric build numbers (at least 4 ASCII digits); desktop/web builds count always.
pub fn is_counted_scroll_flash(client: &str, build: &str) -> bool {
    !matches!(client, "ios" | "android")
        || (build.len() >= 4 && build.bytes().all(|sign| sign.is_ascii_digit()))
}

/// Pure representation of one waiting queue item for experience checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueWaitRow {
    pub accepted_at_ms: i64,
    pub is_queued: bool,
    pub is_claimed: bool,
    pub is_started: bool,
    pub is_user_wait: bool,
}

/// Pure representation of one completed message read wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadWaitRow {
    pub waited_ms: i64,
    pub steered: bool,
}

/// Pure per-agent facts fed to [`evaluate_agent_checks`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AgentCheckInput {
    pub queue: Vec<QueueWaitRow>,
    pub parked: Option<i64>,
    pub paused: bool,
    pub reads: Vec<ReadWaitRow>,
    pub failed: usize,
}

/// Evaluates `queue`, `wait`, and `sends` findings for one agent.
pub fn evaluate_agent_checks(
    seen: &mut Seen,
    settings: &ExperienceSettings,
    subject: &str,
    now: i64,
    facts: &AgentCheckInput,
    refusals: usize,
) {
    let day_ago = now.saturating_sub(RECENT_MS);
    let mut current_waits = 0;
    let mut longest = 0;
    let (mut queued, mut claimed, mut parked, mut oldest) = (0, 0, 0, 0);
    let mut stuck = false;
    for row in facts
        .queue
        .iter()
        .filter(|row| !row.is_started && row.is_user_wait)
    {
        let waited = now.saturating_sub(row.accepted_at_ms);
        if waited > settings.wait_ms {
            current_waits += 1;
            longest = longest.max(waited);
        }
        if row.accepted_at_ms >= day_ago {
            if row.is_queued {
                queued += 1;
            } else if row.is_claimed {
                claimed += 1;
            }
            oldest = oldest.max(waited);
            stuck |= waited > settings.stuck_ms;
        }
    }
    if let Some(at) = facts.parked.filter(|at| *at >= day_ago) {
        parked = 1;
        oldest = oldest.max(now.saturating_sub(at));
    }
    if stuck || (facts.paused && queued + parked > 0) {
        seen.add(
            "queue",
            subject,
            format!(
                "Paused: {}. User rows: {queued} queued, {claimed} claimed, {parked} parked. Oldest {} s.",
                facts.paused,
                oldest / 1_000,
            ),
        );
    }

    let mut steered = 0;
    let mut waited = 0;
    for read in &facts.reads {
        if read.waited_ms > settings.wait_ms {
            if read.steered {
                steered += 1;
            } else {
                waited += 1;
            }
            longest = longest.max(read.waited_ms);
        }
    }
    let late = waited + steered + current_waits;
    if late > 0 && late >= settings.wait_count {
        seen.add(
            "wait",
            subject,
            format!(
                "{steered} steered, {waited} waited for a turn, {current_waits} still waiting. Longest {} s.",
                longest / 1_000,
            ),
        );
    }
    evaluate_sends(seen, settings, subject, facts.failed, refusals);
}

/// Evaluates `sends` finding from post-admission failures and refused HTTP sends.
pub fn evaluate_sends(
    seen: &mut Seen,
    settings: &ExperienceSettings,
    subject: &str,
    failed: usize,
    refused: usize,
) {
    let total = failed.saturating_add(refused);
    if total > 0 && total >= settings.failed_sends {
        seen.add(
            "sends",
            subject,
            format!("{failed} failed or cancelled after admission, {refused} refused HTTP sends."),
        );
    }
}

/// Pure input for one artifact decision card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCardInput {
    pub created_at: i64,
    pub deleted: bool,
    pub archived: bool,
    pub pending: bool,
    pub expires_at: Option<i64>,
    pub agent_label: String,
}

/// Evaluates overdue open decision cards across watched agents.
pub fn evaluate_open_cards(
    seen: &mut Seen,
    settings: &ExperienceSettings,
    cards: &[PendingCardInput],
    now: i64,
) {
    let mut count = 0;
    let mut oldest = 0;
    let mut agents: BTreeSet<String> = BTreeSet::new();
    for card in cards {
        let age = now.saturating_sub(card.created_at);
        if age > settings.card_age_ms
            && !card.deleted
            && !card.archived
            && card.pending
            && card.expires_at.is_none_or(|at| at > now)
        {
            count += 1;
            oldest = oldest.max(age);
            agents.insert(card.agent_label.clone());
        }
    }
    if count > 0 {
        let named = agents.into_iter().collect::<Vec<_>>().join(", ");
        seen.add(
            "cards",
            "open",
            format!(
                "{count} open decision cards. Oldest {} h. Agents: {named}.",
                oldest / 3_600_000,
            ),
        );
    }
}

/// Pure telemetry crash candidate row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashSignal {
    pub device: String,
    pub client: String,
    pub event: String,
    pub build: String,
    pub contract: Option<i64>,
    pub report: Option<String>,
}

/// Observed foreground relaunch statistics for one device.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaunchStats {
    pub foreground_sessions: usize,
    pub legacy_requests: usize,
    pub platform: String,
    pub build: String,
    pub contract: Option<i64>,
}

/// Counts crash events represented by one telemetry row (supports MetricKit JSON reports and
/// canonical crash event names).
pub fn crash_event_count(event: &str, report: Option<&str>) -> u64 {
    let event = event.to_ascii_lowercase();
    if event == "metrickit_report" {
        return report
            .and_then(|report| serde_json::from_str::<Value>(report).ok())
            .and_then(|report| report["crashes"].as_u64())
            .unwrap_or(0);
    }
    let kind = event.rsplit(['.', ':']).next().unwrap_or_default();
    u64::from(matches!(
        kind,
        "crash"
            | "app_crash"
            | "app-crash"
            | "fatal"
            | "fatal_error"
            | "fatal-error"
            | "uncaught_exception"
            | "uncaught-exception"
    ))
}

/// Evaluates `app_crash_<platform>` findings per device against `settings.crash_events`.
pub fn evaluate_app_crashes(
    seen: &mut Seen,
    settings: &ExperienceSettings,
    rows: Vec<CrashSignal>,
    launches: &BTreeMap<String, RelaunchStats>,
) {
    #[derive(Default)]
    struct Crashes {
        count: u64,
        build: String,
        contract: Option<i64>,
    }
    let mut crashes: BTreeMap<(String, String), Crashes> = BTreeMap::new();
    for row in rows {
        let count = crash_event_count(&row.event, row.report.as_deref());
        if count == 0 {
            continue;
        }
        let launch = launches.get(&row.device);
        let client = if is_known_platform(&row.client) {
            row.client.as_str()
        } else if !row.client.is_empty() {
            "unknown"
        } else if row.event == "metrickit_report" {
            "ios"
        } else {
            launch
                .filter(|launch| is_known_platform(&launch.platform))
                .map_or("unknown", |launch| launch.platform.as_str())
        };
        let crash = crashes.entry((row.device, client.to_owned())).or_default();
        crash.count = crash.count.saturating_add(count);
        if !row.build.is_empty() {
            crash.build = row.build;
        }
        if row.contract.is_some() {
            crash.contract = row.contract;
        }
    }
    let threshold = u64::try_from(settings.crash_events).unwrap_or(u64::MAX);
    for ((device, client), crash) in crashes {
        if crash.count < threshold {
            continue;
        }
        let launch = launches.get(&device);
        let matching_launch = launch.filter(|launch| launch.platform == client);
        let build = if !crash.build.is_empty() {
            &crash.build
        } else {
            matching_launch.map_or("unknown", |launch| launch.build.as_str())
        };
        let contract = crash
            .contract
            .or_else(|| matching_launch.and_then(|launch| launch.contract))
            .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        let foreground = launch.map_or(0, |launch| launch.foreground_sessions);
        let legacy = launch.map_or(0, |launch| launch.legacy_requests);
        seen.add(
            &format!("app_crash_{client}"),
            &device,
            format!(
                "{} crash events. {foreground} observed foreground sessions. {legacy} unmarked requests to /devices or /server-info. Build {build}. Contract {contract}.",
                crash.count,
            ),
        );
    }
}

/// Aggregated scroll-flash data for one `(device, client)` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollFlashSummary {
    pub count: u64,
    pub first_at: i64,
    pub newest_at: i64,
    pub rule: String,
    pub causes: Vec<String>,
}

/// Evaluates `scroll_flash_<platform>` findings per device.
pub fn evaluate_scroll_flashes(
    seen: &mut Seen,
    by_device: &BTreeMap<(String, String), ScrollFlashSummary>,
    format_hhmm: impl Fn(i64) -> String,
) {
    for ((device, client), flashes) in by_device {
        if flashes.count == 0 || !is_known_platform(client) {
            continue;
        }
        let causes = if flashes.causes.is_empty() {
            "no cause reported".to_owned()
        } else {
            flashes.causes.join(", ")
        };
        let plural = if flashes.count == 1 { "" } else { "es" };
        seen.add(
            &format!("scroll_flash_{client}"),
            device,
            format!(
                "{} chat-view scroll flash{plural} since {} on {client}; the newest at {}: {}, with {causes}.",
                flashes.count,
                format_hhmm(flashes.first_at),
                format_hhmm(flashes.newest_at),
                flashes.rule,
            ),
        );
    }
}

/// Classified worker command step for release-hold monitoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseStep {
    Check(&'static str),
    Other,
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

/// Classifies a worker argv vector into a check/test step, non-check build step, or irrelevant.
pub fn classify_release_step(args: &[String]) -> Option<ReleaseStep> {
    let (command, args) = args.split_first()?;
    let (command, args) = match basename(command) {
        "sh" | "bash" | "dash" | "zsh" => {
            let (script, rest) = args.split_first()?;
            (script, rest)
        }
        _ => (command, args),
    };
    let action = args.first().map(String::as_str);
    let has = |actions: &[&str]| args.iter().any(|arg| actions.contains(&arg.as_str()));
    Some(match (basename(command), action) {
        ("cargo", Some("check")) => ReleaseStep::Check("cargo check"),
        ("cargo", Some("clippy")) => ReleaseStep::Check("cargo clippy"),
        ("cargo", Some("test")) => ReleaseStep::Check("cargo test"),
        ("cargo-clippy", _) => ReleaseStep::Check("cargo clippy"),
        ("pytest" | "py.test", _) => ReleaseStep::Check("pytest"),
        ("python" | "python3", Some("-m")) if args.get(1).is_some_and(|arg| arg == "pytest") => {
            ReleaseStep::Check("python -m pytest")
        }
        ("swift", Some("test")) => ReleaseStep::Check("swift test"),
        ("xcodebuild", _) if has(&["build", "archive", "install", "build-for-testing"]) => {
            ReleaseStep::Other
        }
        ("xcodebuild", _) if has(&["test", "test-without-building"]) => {
            ReleaseStep::Check("xcodebuild test")
        }
        ("cargo" | "swift" | "xcodebuild" | "ssh", _) => ReleaseStep::Other,
        _ => return None,
    })
}

/// Whether a background job is eligible for release-hold checking.
pub fn is_release_job_eligible(
    running: bool,
    kind: &str,
    started_at_ms: i64,
    settings: &ExperienceSettings,
    now: i64,
) -> bool {
    running
        && matches!(kind, "check" | "test")
        && settings.release_kinds.contains(kind)
        && now.saturating_sub(started_at_ms) > settings.release_hold_ms
}

/// Evaluates whether an eligible running job is held by an active check/test command.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_release_hold(
    seen: &mut Seen,
    settings: &ExperienceSettings,
    job_id: &str,
    running: bool,
    kind: &str,
    started_at_ms: i64,
    commands: &[(ReleaseStep, i64)],
    now: i64,
    format_clock: impl Fn(i64) -> String,
) {
    if !is_release_job_eligible(running, kind, started_at_ms, settings, now) {
        return;
    }
    let mut active = None;
    for &(step, elapsed) in commands {
        match step {
            ReleaseStep::Other => return,
            ReleaseStep::Check(name) => {
                if active.is_none_or(|(_, age)| elapsed > age) {
                    active = Some((name, elapsed));
                }
            }
        }
    }
    let Some((name, elapsed)) = active else {
        return;
    };
    let started = started_at_ms.max(now.saturating_sub(elapsed));
    let held = now.saturating_sub(started);
    if held > settings.release_hold_ms {
        seen.add(
            "release",
            job_id,
            format!(
                "Registered kind {kind}. Active step {name} has held the release for {} min, since {}.",
                held / 60_000,
                format_clock(started),
            ),
        );
    }
}

/// Evaluates unhealthy managed-skill links across `claude`, `codex`, and `agy`.
pub fn evaluate_unhealthy_skills(seen: &mut Seen, skills: &[Value]) {
    for backend in ["claude", "codex", "agy"] {
        let broken = skills
            .iter()
            .filter(|skill| {
                skill["enabled"] == true
                    && skill["links"]
                        .get(backend)
                        .is_some_and(|link| link != "healthy")
            })
            .filter_map(|skill| skill["id"].as_str())
            .collect::<Vec<_>>();
        if !broken.is_empty() {
            seen.add(
                "skills",
                backend,
                format!("Unhealthy skill links: {}.", broken.join(", ")),
            );
        }
    }
}
