//! A label that outlived the work behind it.
//!
//! An agent says in a few words what it is busy with beyond its turns (work it left
//! running), and the apps draw it as working while it says so. A label nobody took back
//! would draw it so for ever. So an idle agent's own label older than two hours is taken
//! back, and what it rested in settles to idle; the apps are told to read the rows again
//! (`agent-roster`, `stale-work`). The rule is the Python Host's (`custom_status_due`,
//! [`clarp_kernel::helpers::status_due`], held by its own answers); here it is looked at
//! now and then, as the helpers are. A label set again since it was looked at stands: the
//! agent takes back only the one that was set at the time it was looked at.

use std::sync::Arc;
use std::time::Duration;

use clarp_kernel::helpers;
use tokio::sync::broadcast;

use crate::edge::App;

/// Sleep ceiling when no non-janitor agent currently has a custom work-status label, or when
/// the earliest label expiry is further away. Wakes immediately when an agent sets a label.
const IDLE_CAP: Duration = Duration::from_secs(600);
/// Intervals below this threshold are explicit test cadences and preserve fixed polling.
const FAST_TEST_THRESHOLD: Duration = Duration::from_secs(5);

fn earliest_label_due_ms(app: &App) -> Option<i64> {
    let directory = app.fleet.directory();
    directory
        .members
        .iter()
        .filter(|member| !member.record.is_janitor)
        .filter_map(|member| {
            let view = member.agent.view();
            let set_at = view.status.label_at_ms?;
            (!view.status.label.trim().is_empty())
                .then_some(set_at.saturating_add(app.config.status_ttl_ms))
        })
        .min()
}

fn next_sleep(
    now_ms: i64,
    earliest_due_ms: Option<i64>,
    every: Duration,
    idle_cap: Duration,
) -> Duration {
    if every < FAST_TEST_THRESHOLD || every >= idle_cap {
        return every;
    }
    match earliest_due_ms {
        None => idle_cap,
        Some(due) if due <= now_ms => every,
        Some(due) => {
            let rem_ms = u64::try_from(due.saturating_sub(now_ms)).unwrap_or(0);
            Duration::from_millis(rem_ms).clamp(every, idle_cap)
        }
    }
}

async fn wait_for_label_change(
    events: &mut broadcast::Receiver<Arc<crate::hub::Published>>,
    app: &App,
    had_labels: bool,
) {
    loop {
        match events.recv().await {
            Ok(event) => {
                let wake = if !had_labels {
                    (event.json.contains("\"agent-activity\"")
                        || event.json.contains("\"agent-state\""))
                        && earliest_label_due_ms(app).is_some()
                } else {
                    event.json.contains("\"agent-state\"")
                        || event.json.contains("\"helper-state\"")
                        || event.json.contains("\"background-job\"")
                };
                if wake {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => return,
            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

/// Looks now and then for labels that outlived their time. Sleeps up to [`IDLE_CAP`] when no
/// non-janitor agent holds a custom label (or until the earliest label TTL), waking when
/// activity introduces a label.
pub fn run(app: &App) {
    let app = app.clone();
    tokio::spawn(async move {
        let every = Duration::from_millis(app.config.helpers_checked_every_ms.max(50));
        let mut events = app.hub.resume(None).live;
        loop {
            while matches!(
                events.try_recv(),
                Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_))
            ) {}
            let now = app.clock.now_ms();
            let earliest_due = earliest_label_due_ms(&app);
            let wait = next_sleep(now, earliest_due, every, IDLE_CAP);
            if wait > every {
                let had_labels = earliest_due.is_some();
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = wait_for_label_change(&mut events, &app, had_labels) => {}
                }
            } else {
                tokio::time::sleep(wait).await;
            }
            retire_due(&app).await;
        }
    });
}

/// Takes back every label that is due, and tells the apps of each.
pub async fn retire_due(app: &App) {
    let now = app.clock.now_ms();
    let directory = app.fleet.directory();
    for member in &directory.members {
        if member.record.is_janitor {
            continue;
        }
        let view = member.agent.view();
        let (label, set_at) = (&view.status.label, view.status.label_at_ms);
        if label.trim().is_empty() || set_at.is_none() {
            continue;
        }
        let doing = crate::fleet::doing(&directory.members, member);
        let due = helpers::status_due(label, set_at, false, &doing, now, app.config.status_ttl_ms);
        let Some(set_at) = set_at.filter(|_| due) else {
            continue;
        };
        match member.agent.retire_label(set_at).await {
            Ok(true) => {
                eprintln!(
                    "clarp-host: staleWorkStatusCleared {} ({} min old)",
                    member.record.session,
                    (now - set_at) / 60_000
                );
                app.hub.publish(
                    crate::wire::roster("stale-work", &member.record.session),
                    now,
                );
            }
            // Set again since it was looked at: it stands.
            Ok(false) => {}
            // Nothing is lost but this look: the next one tries again. It is said.
            Err(why) => eprintln!(
                "clarp-host: the stale label of {} could not be taken back: {}",
                member.record.session, why.0
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_sleep_idles_without_labels_and_respects_deadlines_and_test_cadence() {
        let every = Duration::from_secs(60);
        let now = 10_000_000;
        // No labels -> sleep IDLE_CAP (600s).
        assert_eq!(next_sleep(now, None, every, IDLE_CAP), IDLE_CAP);
        // Label due in 3 minutes -> sleep exact 3 minutes.
        assert_eq!(
            next_sleep(now, Some(now + 180_000), every, IDLE_CAP),
            Duration::from_secs(180)
        );
        // Label due in 2 hours -> capped at IDLE_CAP (600s).
        assert_eq!(
            next_sleep(now, Some(now + 7_200_000), every, IDLE_CAP),
            IDLE_CAP
        );
        // Label already past TTL -> poll at `every` (60s).
        assert_eq!(next_sleep(now, Some(now - 1_000), every, IDLE_CAP), every);
        // Fast test cadence preserved.
        let fast = Duration::from_millis(50);
        assert_eq!(next_sleep(now, None, fast, IDLE_CAP), fast);
        // Explicit slow test interval (e.g., 1h) preserved.
        let slow = Duration::from_secs(3_600);
        assert_eq!(next_sleep(now, None, slow, IDLE_CAP), slow);
    }
}
