//! Observe one window of Host state. Refused reads leave that finding open.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use clarp_actor::{QueueItemStatus, Waiting};
use clarp_kernel::experience::{Window, is_user_wait};
use clarp_store_sqlite::client_events::CrashCandidate;
use futures_util::{StreamExt as _, stream};
use jiff::tz::TimeZone;
use serde_json::Value;

use crate::edge::App;
use crate::fleet::{Directory, Member};

use super::{Relaunches, book::Seen, release, settings::Settings};

const RECENT_MS: i64 = 24 * 60 * 60 * 1_000;

pub(crate) struct AgentFacts {
    pub queue: Vec<Waiting>,
    pub parked: Option<i64>,
    pub paused: bool,
    pub window: Window,
}

fn agent(
    seen: &mut Seen,
    settings: &Settings,
    subject: &str,
    now: i64,
    facts: &AgentFacts,
    refusals: usize,
) {
    let day_ago = now.saturating_sub(RECENT_MS);
    let mut current_waits = 0;
    let mut longest = 0;
    let (mut queued, mut claimed, mut parked, mut oldest) = (0, 0, 0, 0);
    let mut stuck = false;
    for row in facts.queue.iter().filter(|row| {
        row.status != QueueItemStatus::Started
            && is_user_wait(&row.origin, &row.client_id, row.sender_agent_id.is_some())
    }) {
        let waited = now.saturating_sub(row.accepted_at_ms);
        if waited > settings.wait_ms {
            current_waits += 1;
            longest = longest.max(waited);
        }
        if row.accepted_at_ms >= day_ago {
            match row.status {
                QueueItemStatus::Queued => queued += 1,
                QueueItemStatus::Claimed => claimed += 1,
                QueueItemStatus::Started => {}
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
        seen.add("queue", subject, format!(
            "Paused: {}. User rows: {queued} queued, {claimed} claimed, {parked} parked. Oldest {} s.",
            facts.paused, oldest / 1_000,
        ));
    }

    let mut steered = 0;
    let mut waited = 0;
    for read in &facts.window.reads {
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
        seen.add("wait", subject, format!(
            "{steered} steered, {waited} waited for a turn, {current_waits} still waiting. Longest {} s.",
            longest / 1_000,
        ));
    }
    sends(seen, settings, subject, facts.window.failed, refusals);
}

fn sends(seen: &mut Seen, settings: &Settings, subject: &str, failed: usize, refused: usize) {
    let total = failed.saturating_add(refused);
    if total > 0 && total >= settings.failed_sends {
        seen.add(
            "sends",
            subject,
            format!("{failed} failed or cancelled after admission, {refused} refused HTTP sends."),
        );
    }
}

fn watched(directory: &Directory) -> impl Iterator<Item = &Arc<Member>> {
    directory
        .members
        .iter()
        .chain(&directory.janitors)
        .filter(|member| !member.record.is_test && member.record.archived_at_ms.is_none())
}

fn cards(seen: &mut Seen, settings: &Settings, directory: &Directory, now: i64) {
    let mut count = 0;
    let mut oldest = 0;
    let mut agents: BTreeSet<String> = BTreeSet::new();
    for member in watched(directory) {
        let view = member.agent.view();
        if view.broken.is_some() {
            seen.unavailable_kinds.insert("cards");
        }
        for card in view.books.artifacts.artifacts() {
            let age = now.saturating_sub(card.created_at);
            if age > settings.card_age_ms
                && card.deleted_at.is_none()
                && card.archived_at.is_none()
                && card.decision.as_ref().is_some_and(|decision| {
                    decision.status == "pending" && decision.expires_at.is_none_or(|at| at > now)
                })
            {
                count += 1;
                oldest = oldest.max(age);
                agents.insert(super::book::agent_label(
                    &member.record.persona,
                    &member.record.session,
                ));
            }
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

fn crash_count(row: &CrashCandidate) -> u64 {
    let event = row.event.to_ascii_lowercase();
    if event == "metrickit_report" {
        return row
            .report
            .as_deref()
            .and_then(|report| serde_json::from_str::<Value>(report).ok())
            .and_then(|report| report["crashes"].as_u64())
            .unwrap_or(0);
    }
    // Severity alone is not a crash: the apps also log error and fault
    // levels for background sync, reconnects, hangs, and other diagnostics.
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

pub(super) fn platform(value: &str) -> bool {
    matches!(value, "ios" | "android" | "desktop" | "web")
}

#[derive(Default)]
struct Crashes {
    count: u64,
    build: String,
    contract: Option<i64>,
}

fn app_crashes(
    seen: &mut Seen,
    settings: &Settings,
    rows: Vec<CrashCandidate>,
    launches: &BTreeMap<String, Relaunches>,
) {
    let mut crashes: BTreeMap<(String, String), Crashes> = BTreeMap::new();
    for row in rows {
        let count = crash_count(&row);
        if count == 0 {
            continue;
        }
        let launch = launches.get(&row.device);
        let client = if platform(&row.client) {
            row.client.as_str()
        } else if !row.client.is_empty() {
            "unknown"
        } else if row.event == "metrickit_report" {
            "ios"
        } else {
            launch
                .filter(|launch| platform(&launch.platform))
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

/// The finding kinds of the apps' chat-view scroll flashes, one for each platform (family
/// `scroll_flash`).
const SCROLL_FLASH_KINDS: [&str; 4] = [
    "scroll_flash_ios",
    "scroll_flash_android",
    "scroll_flash_desktop",
    "scroll_flash_web",
];

/// Whether an app's scroll flash is counted: a phone app's (`ios`, `android`) only from a
/// released build number, all digits and at least four of them. The iOS app's debug and
/// simulator builds report `1`, and jumps are made on purpose on one while it is worked on; a
/// test build that names itself (`1112-synthetic`, `1152-debug`) is no released build either. A
/// device whose only flashes came from such builds has no finding, so a finding it had clears on
/// the next pass. From Android build 1154 (app commit 7d90af77) on, the Android app marks a build
/// that is not a release (`<code>-debug`, `<code>-emulator`), so only its release builds count;
/// an older Android build reports its bare version code (the commit count) from every build type,
/// debug and emulator builds included, and its flashes count from every build. The desktop and
/// web apps report versions such as `0.1.0`, not build numbers: their flashes count as they come.
pub(super) fn counted(client: &str, build: &str) -> bool {
    !matches!(client, "ios" | "android")
        || (build.len() >= 4 && build.bytes().all(|sign| sign.is_ascii_digit()))
}

/// How long a device's scroll-flash finding stays open after its newest flash.
pub(super) const FLASH_OPEN_MS: i64 = 24 * 60 * 60 * 1000;

/// One chat-view scroll flash a device reported within the last 24 hours is a finding of that
/// device (`scroll_flash_<platform>`); it clears 24 hours after the device's newest flash.
fn scroll_flashes(seen: &mut Seen, by_device: &crate::client_events::ByDevice, zone: &TimeZone) {
    let hours = |ms: i64| {
        jiff::Timestamp::from_millisecond(ms)
            .map(|at| at.to_zoned(zone.clone()).strftime("%H:%M").to_string())
            .unwrap_or_default()
    };
    for ((device, client), flashes) in by_device {
        if flashes.count == 0 || !platform(client) {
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
                hours(flashes.first_at),
                hours(flashes.newest_at),
                flashes.rule,
            ),
        );
    }
}

pub(super) async fn collect(app: &App, settings: &Settings, since: i64, now: i64) -> Seen {
    let directory = app.fleet.directory();
    let mut seen = Seen::default();
    let refusals = app.experience.refusals(since, now);

    let members: Vec<_> = watched(&directory).cloned().collect();
    let mut agents = stream::iter(members)
        .map(|member| async move {
            let facts =
                tokio::time::timeout(Duration::from_secs(2), member.agent.experience(since, now))
                    .await;
            (member, facts)
        })
        .buffer_unordered(8);
    while let Some((member, facts)) = agents.next().await {
        let id = member.record.agent_id.as_str();
        let refused = refusals.get(id).copied().unwrap_or(0);
        if let Ok(Ok(facts)) = facts {
            agent(&mut seen, settings, id, now, &facts, refused);
        } else {
            eprintln!("clarp-host: experience-watch could not read sends/queue of {id}");
            for kind in ["wait", "queue", "sends"] {
                seen.missing(kind, id);
            }
            sends(&mut seen, settings, id, 0, refused);
        }
        let view = member.agent.view();
        if view.broken.is_some() {
            seen.unavailable_kinds.insert("release");
        }
        if let Some(since) = view.stalled_since {
            seen.add("stall", id, format!(
                "The running tool has gone silent with a user message queued. No output since {}. Use Stop to release the turn.",
                super::clock(since, &jiff::tz::TimeZone::system()),
            ));
        }
        for job in &view.jobs {
            release::collect(&mut seen, settings, job, now);
        }
    }

    cards(&mut seen, settings, &directory, now);
    match app.fleet.computer_jobs().await {
        Ok(jobs) => {
            for job in &jobs {
                release::collect(&mut seen, settings, job, now);
            }
        }
        Err(why) => {
            seen.unavailable_kinds.insert("release");
            eprintln!(
                "clarp-host: experience-watch could not read computer jobs: {}",
                why.0
            );
        }
    }

    match crate::client_events::crash_candidates(app, since, now).await {
        Ok(rows) => app_crashes(
            &mut seen,
            settings,
            rows,
            &app.experience.relaunches(since, now),
        ),
        Err(why) => {
            seen.unavailable_kinds.extend([
                "app_crash_ios",
                "app_crash_android",
                "app_crash_desktop",
                "app_crash_web",
                "app_crash_unknown",
            ]);
            eprintln!("clarp-host: experience-watch could not read crash signals: {why}");
        }
    }

    // A device's flashes of the last 24 hours, whatever the pass's window: the finding stays
    // open until a day has passed without one.
    let since = now.saturating_sub(FLASH_OPEN_MS);
    match crate::client_events::flashes(app, since, now, counted).await {
        Ok(by_device) => scroll_flashes(&mut seen, &by_device, &TimeZone::system()),
        Err(why) => {
            seen.unavailable_kinds.extend(SCROLL_FLASH_KINDS);
            eprintln!("clarp-host: experience-watch could not read scroll flashes: {why}");
        }
    }

    match crate::managed_skills::status(app).await {
        Ok(skills) => {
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
        Err(why) => {
            seen.unavailable_kinds.insert("skills");
            eprintln!(
                "clarp-host: experience-watch could not read managed skills: {}",
                why.message()
            );
        }
    }
    seen
}


#[cfg(test)]
mod tests;
