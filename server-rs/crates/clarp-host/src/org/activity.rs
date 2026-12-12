//! Work that would be interrupted by scaling this Host to zero. No agent
//! names, logs or app-presence signals cross the organization boundary.
use crate::edge::{ApiError, App, Presented, Principal};
use crate::fleet::FleetHandle;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Copy, Clone, Serialize)]
struct Activity {
    active_turns: usize,
    active_jobs: usize,
    keep_awake: bool,
}

async fn snapshot(fleet: &FleetHandle) -> Result<Activity, ApiError> {
    let mut active_jobs = fleet.active_computer_jobs().await?;
    let directory = fleet.directory();
    let agents = directory
        .members
        .iter()
        .chain(&directory.janitors)
        .chain(directory.oracle_internal.iter());
    // Use the same mirror rules as the roster without materializing rows or
    // cloning any job payloads. Count each helper's own work on its own row.
    let mut helpers: HashMap<&str, Vec<&str>> = HashMap::new();
    for member in agents.clone() {
        if member.record.is_helper()
            && let Some(parent) = member.record.parent_agent_id.as_deref()
        {
            helpers
                .entry(parent)
                .or_default()
                .push(&member.record.session);
        }
    }
    let mut active_turns = 0;
    for member in agents {
        let view = member.agent.view();
        active_turns += usize::from(view.status.live.is_some());
        let children = helpers
            .get(member.record.agent_id.as_str())
            .map_or(&[][..], Vec::as_slice);
        active_jobs += view
            .jobs
            .iter()
            .filter(|job| {
                job.status.is_active()
                    && !view.mirrored_provider(&job.id)
                    && crate::wire::mirrored_helper(job, children).is_none()
            })
            .count();
    }
    Ok(Activity {
        active_turns,
        active_jobs,
        keep_awake: active_turns != 0 || active_jobs != 0,
    })
}

pub(crate) async fn get(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if presented != Presented::Header
        || principal != Principal::Administrator
        || principal.is_agent_request(&headers)
    {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "Host owner required"));
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(snapshot(&app.fleet).await?),
    )
        .into_response())
}

#[derive(Clone)]
struct Reporter {
    agent: ureq::Agent,
    url: String,
    token: String,
}

impl Reporter {
    fn new(mode: Option<&str>, org: Option<&str>, token: Option<String>) -> Option<Self> {
        if mode != Some("managed") {
            return None;
        }
        let org = super::org_base(org?)?;
        let token = token.filter(|t| !t.trim().is_empty())?;
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .build()
            .into();
        Some(Self {
            agent,
            url: format!("{org}/v1/me/host/activity"),
            token,
        })
    }

    fn post(&self, activity: Activity) -> Outcome {
        let response = self
            .agent
            .post(&self.url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .send_json(activity);
        match response.map(|r| r.status().as_u16()) {
            Ok(200..=299) => Outcome::Sent,
            Ok(401 | 403) => Outcome::Denied,
            _ => Outcome::Failed,
        }
    }
}

enum Outcome {
    Sent,
    Failed,
    Denied,
}

#[derive(Default)]
struct Schedule {
    last: Option<bool>,
    next: Option<Instant>,
    failures: usize,
}

impl Schedule {
    fn due(&self, active: bool, now: Instant) -> bool {
        self.last != Some(active) || self.next.is_some_and(|t| t <= now)
    }

    fn sent(&mut self, active: bool, now: Instant, failed: bool) {
        if self.last != Some(active) || !failed {
            self.failures = 0;
        }
        self.last = Some(active);
        // An idle transition has a finite retry budget. A busy Host also
        // sends a fresh observation periodically, even after an Org outage.
        let mut delay = active.then_some(120);
        if failed && let Some(seconds) = [2, 8, 30].get(self.failures) {
            delay = Some(*seconds);
            self.failures += 1;
        }
        self.next = delay.map(|secs| now + Duration::from_secs(secs));
    }
}

/// Only a managed instance reports. Startup is an observation too, so that
/// recovered jobs re-enroll and a restart into idle drops an old lease.
pub fn start(app: &App) {
    if app.config.auth_token.is_empty() {
        return;
    }
    let Some(sender) = Reporter::new(
        std::env::var("POD_HOST_MODE").ok().as_deref(),
        app.config.org_url.as_deref(),
        super::host_token(),
    ) else {
        return;
    };
    let fleet = app.fleet.clone();
    tokio::spawn(async move {
        let mut schedule = Schedule::default();
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let Ok(activity) = snapshot(&fleet).await else {
                continue;
            };
            if !schedule.due(activity.keep_awake, Instant::now()) {
                continue;
            }
            // Single flight keeps old retries from racing later transitions.
            let send = sender.clone();
            let outcome = tokio::task::spawn_blocking(move || send.post(activity)).await;
            if matches!(outcome, Ok(Outcome::Denied)) {
                break;
            }
            schedule.sent(
                activity.keep_awake,
                Instant::now(),
                !matches!(outcome, Ok(Outcome::Sent)),
            );
        }
    });
}

#[cfg(test)]
mod tests;
