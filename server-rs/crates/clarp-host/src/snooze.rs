//! Host-side chat snooze lifecycle (issue #871, feature `chat_snooze`).
//!
//! Keeps a chat's `snoozed_until` consistent across every app: clears it automatically when its
//! deadline passes or when a new message from the agent arrives, broadcasting `agent-roster`
//! `snooze-changed` on every transition without polling.

use std::time::Duration;

use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;

use crate::edge::App;
use crate::fleet::Amend;

/// Starts the event-driven snooze watcher for this Host.
pub fn run(app: &App) {
    let app = app.clone();
    tokio::spawn(async move {
        let mut events = app.hub.resume(None).live;
        expire_due(&app).await;
        loop {
            let next_ms = next_expiry(&app);
            let wait = async {
                match next_ms {
                    Some(until) => {
                        let remaining = until.saturating_sub(app.clock.now_ms()).max(0);
                        let millis = u64::try_from(remaining).unwrap_or(u64::MAX);
                        tokio::time::sleep(Duration::from_millis(millis)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                () = wait => {
                    expire_due(&app).await;
                }
                received = events.recv() => match received {
                    Ok(published) => {
                        if published.json.contains("\"user-notification\"") {
                            maybe_wake_on_message(&app, &published.json).await;
                        }
                        // `snooze-changed` falls through to recompute `next_ms` on next iteration.
                    }
                    Err(RecvError::Lagged(_)) => {
                        expire_due(&app).await;
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    });
}

fn next_expiry(app: &App) -> Option<i64> {
    let directory = app.fleet.directory();
    directory
        .members
        .iter()
        .filter(|m| !m.record.is_oracle_internal)
        .filter_map(|m| m.record.snoozed_until)
        .min()
}

async fn expire_due(app: &App) {
    let now = app.clock.now_ms();
    let due: Vec<String> = {
        let directory = app.fleet.directory();
        directory
            .members
            .iter()
            .filter(|m| !m.record.is_oracle_internal)
            .filter(|m| m.record.snoozed_until.is_some_and(|until| until <= now))
            .map(|m| m.record.agent_id.clone())
            .collect()
    };
    for agent_id in due {
        let _ = app.fleet.amend(agent_id, Amend::Snooze(None)).await;
    }
}

async fn maybe_wake_on_message(app: &App, raw: &str) {
    let Ok(event) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    if event["type"] != "user-notification" {
        return;
    }
    if matches!(
        event.get("event").and_then(Value::as_str),
        Some("failed" | "job_done" | "helper_report" | "account" | "call")
    ) {
        return;
    }
    let key = event
        .get("agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            event
                .get("session")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let Some(key) = key else {
        return;
    };
    let snoozed_id = {
        let directory = app.fleet.directory();
        directory
            .by_id(key)
            .or_else(|| directory.by_session(key).map(std::sync::Arc::as_ref))
            .filter(|m| m.record.snoozed_until.is_some())
            .map(|m| m.record.agent_id.clone())
    };
    if let Some(agent_id) = snoozed_id {
        let _ = app.fleet.amend(agent_id, Amend::Snooze(None)).await;
    }
}
