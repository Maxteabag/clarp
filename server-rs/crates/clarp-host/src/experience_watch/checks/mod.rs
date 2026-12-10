//! Observe one window of Host state. Refused reads leave that finding open.
//!
//! Pure classifiers and evaluators live in [`clarp_experience::classifiers`]; this module gathers
//! live facts from the Host's fleet, agents, telemetry store, and managed skills.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use clarp_actor::{QueueItemStatus, Waiting};
use clarp_experience::{
    APP_CRASH_KINDS, AgentCheckInput, CrashSignal, PendingCardInput, QueueWaitRow, ReadWaitRow,
    SCROLL_FLASH_KINDS, ScrollFlashSummary, evaluate_agent_checks, evaluate_app_crashes,
    evaluate_open_cards, evaluate_scroll_flashes, evaluate_sends, evaluate_unhealthy_skills,
    is_counted_scroll_flash, is_known_platform,
};
use clarp_kernel::experience::{Window, is_user_wait};
use clarp_store_sqlite::client_events::CrashCandidate;
use futures_util::{StreamExt as _, stream};
use jiff::tz::TimeZone;

use crate::edge::App;
use crate::fleet::{Directory, Member};

use super::{Relaunches, book::Seen, release, settings::Settings};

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
    let input = AgentCheckInput {
        queue: facts
            .queue
            .iter()
            .map(|row| QueueWaitRow {
                accepted_at_ms: row.accepted_at_ms,
                is_queued: row.status == QueueItemStatus::Queued,
                is_claimed: row.status == QueueItemStatus::Claimed,
                is_started: row.status == QueueItemStatus::Started,
                is_user_wait: is_user_wait(
                    &row.origin,
                    &row.client_id,
                    row.sender_agent_id.is_some(),
                ),
            })
            .collect(),
        parked: facts.parked,
        paused: facts.paused,
        reads: facts
            .window
            .reads
            .iter()
            .map(|read| ReadWaitRow {
                waited_ms: read.waited_ms,
                steered: read.steered,
            })
            .collect(),
        failed: facts.window.failed,
    };
    evaluate_agent_checks(seen, settings, subject, now, &input, refusals);
}

fn sends(seen: &mut Seen, settings: &Settings, subject: &str, failed: usize, refused: usize) {
    evaluate_sends(seen, settings, subject, failed, refused);
}

fn watched(directory: &Directory) -> impl Iterator<Item = &Arc<Member>> {
    directory
        .members
        .iter()
        .chain(&directory.janitors)
        .filter(|member| !member.record.is_test && member.record.archived_at_ms.is_none())
}

fn cards(seen: &mut Seen, settings: &Settings, directory: &Directory, now: i64) {
    let mut inputs = Vec::new();
    for member in watched(directory) {
        let view = member.agent.view();
        if view.broken.is_some() {
            seen.unavailable_kinds.insert("cards");
        }
        let label = super::book::agent_label(&member.record.persona, &member.record.session);
        for card in view.books.artifacts.artifacts() {
            let (pending, expires_at) = card.decision.as_ref().map_or((false, None), |decision| {
                (decision.status == "pending", decision.expires_at)
            });
            inputs.push(PendingCardInput {
                created_at: card.created_at,
                deleted: card.deleted_at.is_some(),
                archived: card.archived_at.is_some(),
                pending,
                expires_at,
                agent_label: label.clone(),
            });
        }
    }
    evaluate_open_cards(seen, settings, &inputs, now);
}

pub(super) fn platform(value: &str) -> bool {
    is_known_platform(value)
}

fn app_crashes(
    seen: &mut Seen,
    settings: &Settings,
    rows: Vec<CrashCandidate>,
    launches: &BTreeMap<String, Relaunches>,
) {
    let signals = rows
        .into_iter()
        .map(|row| CrashSignal {
            device: row.device,
            client: row.client,
            event: row.event,
            build: row.build,
            contract: row.contract,
            report: row.report,
        })
        .collect();
    evaluate_app_crashes(seen, settings, signals, launches);
}

pub(super) fn counted(client: &str, build: &str) -> bool {
    is_counted_scroll_flash(client, build)
}

pub(super) const FLASH_OPEN_MS: i64 = clarp_experience::FLASH_OPEN_MS;

fn scroll_flashes(seen: &mut Seen, by_device: &crate::client_events::ByDevice, zone: &TimeZone) {
    let summaries: BTreeMap<(String, String), ScrollFlashSummary> = by_device
        .iter()
        .map(|(key, flashes)| {
            (
                key.clone(),
                ScrollFlashSummary {
                    count: flashes.count,
                    first_at: flashes.first_at,
                    newest_at: flashes.newest_at,
                    rule: flashes.rule.clone(),
                    causes: flashes.causes.clone(),
                },
            )
        })
        .collect();
    evaluate_scroll_flashes(seen, &summaries, |ms| {
        jiff::Timestamp::from_millisecond(ms)
            .map(|at| at.to_zoned(zone.clone()).strftime("%H:%M").to_string())
            .unwrap_or_default()
    });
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
            seen.add(
                "stall",
                id,
                format!(
                    "The running tool has gone silent with a user message queued. No output since {}. Use Stop to release the turn.",
                    super::clock(since, &TimeZone::system()),
                ),
            );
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
            seen.unavailable_kinds.extend(APP_CRASH_KINDS);
            eprintln!("clarp-host: experience-watch could not read crash signals: {why}");
        }
    }

    let since = now.saturating_sub(FLASH_OPEN_MS);
    match crate::client_events::flashes(app, since, now, counted).await {
        Ok(by_device) => scroll_flashes(&mut seen, &by_device, &TimeZone::system()),
        Err(why) => {
            seen.unavailable_kinds.extend(SCROLL_FLASH_KINDS);
            eprintln!("clarp-host: experience-watch could not read scroll flashes: {why}");
        }
    }

    match crate::managed_skills::status(app).await {
        Ok(skills) => evaluate_unhealthy_skills(&mut seen, &skills),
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
