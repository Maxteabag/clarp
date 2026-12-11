//! The scheduled Hotseat Janitor. Its owner and generation are checked again after the
//! quota read and inside the provider lock before a decision can move a login.
use super::*;
use clarp_kernel::janitors::adaptive;
use clarp_kernel::seat_switch::{self, Demand};
use std::sync::Arc;
use tokio::sync::broadcast;
const ROLE: &str = "account-hotseat";
/// Defensive sleep ceiling when no scheduled seat check is due sooner or no `account-hotseat`
/// janitor is enabled. Wakes immediately on [`Desk::wake`] or janitor/quota events.
const IDLE_CAP: Duration = Duration::from_secs(300);
/// Sub-second intervals are explicit test cadences and preserve fixed polling.
const FAST_TEST_THRESHOLD: Duration = Duration::from_secs(1);
/// Minimum sleep when a future due timestamp is slightly ahead of `now_ms`.
const MIN_DUE_SLEEP: Duration = Duration::from_millis(50);

async fn owner(app: &App) -> Option<(String, u64, Value)> {
    app.janitors
        .read(app, |book, world, _| {
            let id = book.resolve(ROLE, None, world).ok()??;
            let config = book.configs.get(&id)?;
            let options = clarp_kernel::janitors::option_values(
                ROLE,
                Some(&Value::Object(config.options.clone())),
            )
            .ok()?;
            Some((id, config.generation, Value::Object(options)))
        })
        .await
        .ok()
        .flatten()
}

/// Status reports both a configured account selector and a scheduled switcher.
/// Only a Janitor owner runs the scheduled switcher below.
pub(super) async fn enabled(app: &App) -> bool {
    if app.config.accounts != Accounts::Select || !app.seats.told() {
        return false;
    }
    app.pools.iter().any(|pool| pool.has_selector()) || owner(app).await.is_some()
}

fn next_sleep(
    now_ms: i64,
    due_times: &[Option<i64>],
    has_owner: bool,
    every: Duration,
    idle_cap: Duration,
) -> Duration {
    if every < FAST_TEST_THRESHOLD {
        return every;
    }
    let cap = idle_cap.max(every);
    if !has_owner {
        return cap;
    }
    let mut earliest = cap;
    for due in due_times {
        let wait = match due {
            Some(at) if *at > now_ms => {
                let rem_ms = u64::try_from(at.saturating_sub(now_ms)).unwrap_or(0);
                Duration::from_millis(rem_ms).max(MIN_DUE_SLEEP)
            }
            Some(_) | None => every,
        };
        earliest = earliest.min(wait);
    }
    earliest.min(cap)
}

async fn next_wait(app: &App, every: Duration) -> Duration {
    if every < FAST_TEST_THRESHOLD {
        return every;
    }
    let now = app.clock.now_ms();
    let schedule = app
        .janitors
        .read(app, |book, world, _| {
            let Some(id) = book.resolve(ROLE, None, world).ok().flatten() else {
                return (false, [None, None]);
            };
            let Some(config) = book.configs.get(&id) else {
                return (false, [None, None]);
            };
            let generation = config.generation;
            let due = ["claude", "codex"].map(|tool| {
                let lane = format!("account-switch/{id}/{tool}");
                book.progress
                    .get(&lane)
                    .filter(|progress| progress.generation == generation)
                    .and_then(|progress| progress.next_run_at)
            });
            (true, due)
        })
        .await;
    match schedule {
        Ok((has_owner, due_times)) => next_sleep(now, &due_times, has_owner, every, IDLE_CAP),
        Err(_) => every,
    }
}

fn is_relevant_event(json: &str) -> bool {
    json.contains("\"janitor-changed\"")
        || json.contains("\"janitor-attention\"")
        || json.contains("\"backend-quota\"")
        || json.contains("\"provider-limit\"")
}

async fn wait_relevant_event(
    events: &mut broadcast::Receiver<Arc<crate::hub::Published>>,
    app: &App,
    last_changes: u64,
) {
    loop {
        match events.recv().await {
            Ok(event) => {
                if app.janitors.changes() != last_changes || is_relevant_event(&event.json) {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => return,
            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

pub fn start(app: &App) {
    if app.config.accounts != Accounts::Select || !app.seats.told() {
        return;
    }
    // The account mode and configured tool are fixed for this Host process.
    // Only an admitted worker looks up Janitor owners on subsequent ticks.
    let app = app.clone();
    tokio::spawn(async move {
        let every = Duration::from_millis(app.config.janitors_checked_every_ms.max(50));
        let mut events = app.hub.resume(None).live;
        tokio::select! {
            () = tokio::time::sleep(every) => {}
            () = app.seats.wake.notified() => {}
        }
        loop {
            if let Some((id, generation, options)) = owner(&app).await {
                for provider in ["claude", "codex"] {
                    tick(&app, &id, generation, &options, provider).await;
                }
            }
            while matches!(
                events.try_recv(),
                Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_))
            ) {}
            let changes = app.janitors.changes();
            let wait = next_wait(&app, every).await;
            if app.janitors.changes() == changes {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = app.seats.wake.notified() => {}
                    () = wait_relevant_event(&mut events, &app, changes) => {}
                }
            }
        }
    });
}

pub(super) async fn current(app: &App, run: &str) -> bool {
    app.janitors
        .read(app, |book, world, now| book.is_current(run, world, now))
        .await
        .unwrap_or(false)
}

fn models(
    app: &App,
    tool: &str,
    now: i64,
    base: i64,
    default_model: &str,
) -> (Vec<String>, Vec<String>) {
    if tool != "claude" {
        return (vec![], vec![]);
    }
    let mut needed = Vec::new();
    let mut running = Vec::new();
    let dir = app.fleet.directory();
    for m in dir
        .members
        .iter()
        .filter(|m| m.record.backend == tool && m.record.archived_at_ms.is_none())
    {
        let view = m.agent.view();
        let status = &view.status;
        let model = model_or_default(&m.record.model, default_model);
        let live = status.live.as_ref();
        let runs = live.is_some_and(|t| !waits_for_an_account(t));
        let recent = stopped(status).is_some_and(|(cause, at)| {
            matches!(cause, Cause::UsageLimit)
                && (0..=(base * 2000).max(900000)).contains(&(now - at))
        });
        if !model.is_empty()
            && (live.is_some() || !status.paused && !status.waiting.is_empty() || recent)
        {
            needed.push(model.to_owned());
            if runs {
                running.push(model.to_owned());
            }
        }
    }
    (needed, running)
}

fn model_or_default<'a>(model: &'a str, default_model: &'a str) -> &'a str {
    if model.is_empty() {
        default_model
    } else {
        model
    }
}

async fn tick(app: &App, id: &str, generation: u64, options: &Value, tool: &str) {
    let now = app.clock.now_ms();
    let claude = tool == "claude";
    let base = options[if claude {
        "interval_seconds"
    } else {
        "codex_interval_seconds"
    }]
    .as_i64()
    .unwrap_or(if claude { 300 } else { 900 });
    let floor = options[if claude {
        "claude_min_remaining"
    } else {
        "codex_min_remaining"
    }]
    .as_i64()
    .unwrap_or(if claude { 25 } else { 10 });
    let mode = options["mode"].as_str().unwrap_or("automatic");
    let maximum = options["max_interval_seconds"].as_i64();
    let lane = format!("account-switch/{id}/{tool}");
    let last = {
        let mut state = app.seats.state.lock().await;
        let Some(kept) = state.kept(app).await else {
            return;
        };

        kept.last_switch.get(tool).cloned().unwrap_or(Value::Null)
    };
    let run = app
        .janitors
        .with(app, |book, world, at| {
            if !book
                .configs
                .get(id)
                .is_some_and(|c| c.enabled && c.generation == generation)
            {
                return None;
            }
            let progress = book.progress.entry(lane.clone()).or_default();
            if progress.generation != generation {
                *progress = Default::default();
                progress.generation = generation;
            }
            if progress.next_run_at.is_some_and(|at| now < at) {
                return None;
            }
            let interval =
                adaptive::current(progress.adaptive.get_or_insert_default(), base, maximum);
            progress.next_run_at = Some(now + interval * 1000);
            let request = json!(format!("{id}-{generation}-{tool}-{now}"));
            let run = book
                .begin_run_of(
                    Some(id.to_string()),
                    ROLE,
                    &request,
                    Some(&json!({"summary":tool})),
                    None,
                    world,
                    at,
                )
                .ok()??;
            let rid = run["run_id"].as_str()?;
            book.claim_run(rid, world, at).then(|| rid.to_string())
        })
        .await
        .ok()
        .flatten();
    let Some(run) = run else {
        return;
    };
    let repair_enabled = claude && options.get("auto_repair_auth") == Some(&Value::Bool(true));
    let pre_in_flight = if claude {
        app.seats.repair.in_flight()
    } else {
        Vec::new()
    };
    let read_started_ms = app.clock.now_ms();
    let args: &[&str] = if claude {
        &["list", "--json"]
    } else {
        &["codex", "--json"]
    };
    let read = app
        .seats
        .command(args, if claude { 60 } else { 150 }, None, false)
        .await;
    if !current(app, &run).await {
        return;
    }
    let (mut action, mut error) = (String::from("skip"), String::new());
    let mut accounts = read
        .as_ref()
        .map(|body| seat_switch::parse(tool, body))
        .unwrap_or_default();
    let default_model = if claude {
        crate::models::default_for(app, tool)
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };
    let repair_preview = if claude
        && let Ok(body) = &read
    {
        repair::reconcile_accounts(
            app,
            &mut accounts,
            &repair::Reconcile {
                payload: body,
                requested_model: &default_model,
                read_started_ms,
                enabled: repair_enabled,
                automatic_mode: mode == "automatic",
                pre_in_flight: &pre_in_flight,
            },
        )
        .await
    } else {
        String::new()
    };
    let (required, running) = models(app, tool, now, base, &default_model);
    let decision = seat_switch::decide(
        &accounts,
        Demand {
            floor,
            required: &required,
            running: &running,
            last: &last,
            now,
            cooldown: (3 * base * 1000).max(900000),
        },
    );
    let mut switched = false;
    if let Ok(body) = &read
        && mode == "automatic"
    {
        // No account has room: the owner's reset tool may spend a banked reset, under his
        // rule (every account out, the soonest natural reset more than 48 hours away). An
        // earlier attempt whose outcome is unknown is reconciled first.
        let saved = accounts.iter().map(|seat| seat.alias.clone()).collect();
        let exhausted = decision["action"] == "exhausted";
        reset::consider(app, id, tool, exhausted, body, saved, required.clone()).await;
    }
    if read.is_ok() {
        action = decision["action"].as_str().unwrap_or("skip").into();
        if mode == "automatic" && action == "switch" {
            let target = decision["target"].as_str().unwrap_or("");
            let active = decision["active"].as_str().unwrap_or("");
            if resume::switch_wanted(tool, target).is_ok() {
                let answer =
                    switching::perform(app, tool, target, Some((active, &run, &last))).await;
                if answer.1["reason"] == "superseded" {
                    action = "noop".into();
                } else {
                    switched = answer.1["switched"] == true;
                }
            }
            if action == "switch" && !switched {
                error = format!("{tool}: Hotseat did not confirm the switch");
            }
        }
    } else {
        error = format!("{tool}: Hotseat reading unavailable");
    }
    if !current(app, &run).await {
        return;
    }
    let superseded = action == "noop" && decision["action"] != "noop";
    let (text, normal) = seat_switch::report(tool, &decision, mode, switched);
    let mut summary = if superseded {
        format!(
            "{tool}: the default account was switched while this check ran; deciding again at the next check"
        )
    } else if error.is_empty() || !text.is_empty() {
        normal
    } else {
        error.clone()
    };
    if !superseded && !repair_preview.is_empty() {
        summary = format!("{summary}; {repair_preview}");
    }
    let outcome = if error.is_empty() {
        "completed"
    } else {
        "failed"
    };
    let activity = if !error.is_empty() {
        "failed"
    } else if action == "noop" {
        "idle"
    } else {
        "worked"
    };
    let done = json!({"status":action,"summary":summary,"reason":decision["reason"].as_str().unwrap_or("")});
    let next = app
        .janitors
        .with(app, |book, world, at| {
            if !book
                .complete_run(
                    &run,
                    outcome,
                    Some(&done),
                    &error,
                    Some((activity, &summary)),
                    world,
                    at,
                )
                .ok()?
            {
                return None;
            }
            let progress = book.progress.get_mut(&lane)?;
            let interval = adaptive::advance(
                progress.adaptive.get_or_insert_default(),
                activity,
                &summary,
                (base, maximum),
                Some(now),
            )?;
            progress.next_run_at = Some(now + 1000 * interval);
            progress.next_run_at
        })
        .await
        .ok()
        .flatten();
    let Some(until) = next else { return };
    if superseded {
        return;
    }
    let mut state = app.seats.state.lock().await;
    let Some(kept) = state.kept(app).await else {
        return;
    };
    // A read or a recommendation can finish after a manual switch. Never resume
    // a model, send a push or publish inventory from the superseded decision.
    let latest = kept.last_switch.get(tool).unwrap_or(&Value::Null);
    if (!switched && latest != &last) || (switched && latest["to"] != decision["target"]) {
        return;
    }
    match &read {
        Ok(body) => {
            kept.seats.read(tool, body, now);
            kept.desk.absorb(tool, body, now);
            if let Some(last) = kept.last_switch.get(tool)
                && last["at"].as_i64().is_some_and(|at| at >= now)
                && let Some(target) = last["to"].as_str()
            {
                kept.desk.mark_active(tool, target);
                kept.seats.mark_active(tool, target);
            }
            kept.seats.acted(
                tool,
                &clarp_kernel::seats::Acted {
                    decision: &decision,
                    mode,
                    switched,
                    now,
                    floor_pct: &json!(floor),
                    cadence_s: &json!(base),
                    next_due_at: &json!(until),
                },
            );
        }
        Err(_) => kept.seats.failed(tool, "cli_failed", now),
    }
    let situation = json!([
        action,
        decision["active"],
        decision["target"],
        switched,
        decision["model"]
    ])
    .to_string();
    let distinct = kept.notifications.get(tool) != Some(&situation);
    let notify = action == "exhausted" && distinct;
    if action == "noop" {
        kept.notifications.remove(tool);
    } else {
        kept.notifications.insert(tool.into(), situation);
    }
    if let Ok(data) = serde_json::to_vec(kept) {
        app.fleet.keep_said(KIND, KEPT.into(), Some(data)).await;
    }
    drop(state);
    // Whether another seat would take a turn of a tool near its limit, read just now.
    crate::quota::look_again(app).await;
    let serving = if switched {
        &decision["target"]
    } else {
        &decision["active"]
    };
    if let Some(account) = accounts
        .iter()
        .find(|a| serving.as_str() == Some(a.alias.as_str()))
        && let Some(pool) = app.pools.iter().find(|p| p.tool() == tool)
        && account.remaining.unwrap_or(0) > 0
        && (claude || !switched)
    {
        pool.available(false, |model| {
            account.serves(model_or_default(model, &default_model))
        });
    }
    if notify && let Some(member) = app.fleet.directory().janitor(id) {
        app.pusher.turn_done(crate::pusher::TurnDone {
            order: crate::pusher::observe_order(app.clock.as_ref()),
            // Hotseat exhaustion receipts carry neither a badge nor an unread chat item.
            badge: false,
            unread: false,
            session: member.record.session.clone(),
            persona: member.record.persona.clone(),
            agent_id: member.record.agent_id.clone(),
            notification_id: run.clone(),
            preview: text,
            needs_response: false,
            event: clarp_kernel::notify_events::Event::Account,
            ..crate::pusher::TurnDone::default()
        });
    }
    crate::janitors::changed(app);
    if repair_enabled
        && let Ok(body) = &read
    {
        repair::offer(app, id, generation, &run, body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_sleep_preserves_fast_test_cadence() {
        let fast = Duration::from_millis(100);
        assert_eq!(
            next_sleep(1_000, &[None, None], false, fast, IDLE_CAP),
            fast
        );
        assert_eq!(
            next_sleep(1_000, &[Some(500_000), Some(900_000)], true, fast, IDLE_CAP),
            fast
        );
    }

    #[test]
    fn next_sleep_idles_when_no_owner_is_enabled() {
        let every = Duration::from_secs(2);
        assert_eq!(
            next_sleep(10_000, &[None, None], false, every, IDLE_CAP),
            IDLE_CAP
        );
    }

    #[test]
    fn next_sleep_tracks_earliest_future_deadline_capped_at_idle_cap() {
        let every = Duration::from_secs(2);
        let now = 1_000_000;
        // Claude due in 45s, Codex due in 900s -> sleep exact 45s.
        assert_eq!(
            next_sleep(
                now,
                &[Some(now + 45_000), Some(now + 900_000)],
                true,
                every,
                IDLE_CAP
            ),
            Duration::from_secs(45)
        );
        // Both far in the future -> capped at IDLE_CAP (300s).
        assert_eq!(
            next_sleep(
                now,
                &[Some(now + 600_000), Some(now + 900_000)],
                true,
                every,
                IDLE_CAP
            ),
            IDLE_CAP
        );
        // Very near future deadline -> clamps at MIN_DUE_SLEEP (50ms) rather than delaying to 2s.
        assert_eq!(
            next_sleep(
                now,
                &[Some(now + 10), Some(now + 600_000)],
                true,
                every,
                IDLE_CAP
            ),
            MIN_DUE_SLEEP
        );
    }

    #[test]
    fn next_sleep_backs_off_to_every_when_overdue_or_unscheduled() {
        let every = Duration::from_secs(2);
        let now = 1_000_000;
        assert_eq!(
            next_sleep(
                now,
                &[Some(now - 500), Some(now + 300_000)],
                true,
                every,
                IDLE_CAP
            ),
            every
        );
        assert_eq!(
            next_sleep(now, &[None, Some(now + 300_000)], true, every, IDLE_CAP),
            every
        );
    }

    #[test]
    fn relevant_event_filter_matches_janitor_and_quota_updates_only() {
        assert!(is_relevant_event(
            r#"{"type":"agent-roster","kind":"janitor-changed"}"#
        ));
        assert!(is_relevant_event(
            r#"{"type":"agent-roster","kind":"backend-quota"}"#
        ));
        assert!(is_relevant_event(
            r#"{"type":"provider-limit","kind":"hard_limit"}"#
        ));
        assert!(!is_relevant_event(
            r#"{"type":"transcript-updated","session":"demo"}"#
        ));
    }
}
