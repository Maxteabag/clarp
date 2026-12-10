//! Stored findings and the messages owed for their transitions.
//!
//! Pure state machine types and reconciliation live in [`clarp_experience::book`]; this adapter
//! binds `Row` subject refreshes to the live [`Directory`] and formats local wall clocks via
//! `jiff::tz::TimeZone`.

use jiff::tz::TimeZone;

pub(super) use clarp_experience::{Book, Notice, Row, Seen, agent_label};
use clarp_experience::is_device_kind;

use super::{clock, local, settings::Settings};
use crate::fleet::Directory;

pub(super) fn refresh_subject(row: &mut Row, directory: &Directory) {
    if is_device_kind(&row.kind) {
        if let Some(device) = directory
            .devices
            .values()
            .find(|device| device.device_id == row.subject && !device.name.trim().is_empty())
        {
            row.device_name = Some(device.name.clone());
        }
        return;
    }

    if row.agent_id.is_none() {
        row.agent_id = match row.kind.as_str() {
            "wait" | "queue" | "sends" | "stall" => Some(row.subject.clone()),
            "release" => directory
                .members
                .iter()
                .chain(&directory.janitors)
                .find(|member| {
                    member
                        .agent
                        .view()
                        .jobs
                        .iter()
                        .any(|job| job.id == row.subject)
                })
                .map(|member| member.record.agent_id.clone()),
            _ => None,
        };
    }
    if let Some((name, session)) = row
        .agent_id
        .as_deref()
        .and_then(|id| directory.shown_as(id))
    {
        row.agent_name = Some(name);
        row.agent_session = Some(session);
    }
}

pub(super) fn summary_day(settings: &Settings, zone: &TimeZone, now: i64) -> Option<String> {
    if settings.front_desk.is_empty() {
        return None;
    }
    let time = local(now, zone)?;
    (time.hour() == settings.summary_hour).then(|| time.strftime("%Y-%m-%d").to_string())
}

pub(super) trait BookExt {
    fn reconcile(
        &mut self,
        seen: Seen,
        settings: &Settings,
        directory: &Directory,
        zone: &TimeZone,
        now: i64,
    );
}

impl BookExt for Book {
    fn reconcile(
        &mut self,
        seen: Seen,
        settings: &Settings,
        directory: &Directory,
        zone: &TimeZone,
        now: i64,
    ) {
        let day = summary_day(settings, zone, now);
        self.reconcile_with(
            seen,
            settings,
            now,
            day,
            |row| refresh_subject(row, directory),
            |ms| clock(ms, zone),
        );
    }
}
