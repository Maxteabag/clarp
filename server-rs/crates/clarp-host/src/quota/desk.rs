//! Quota desk state transitions, verification caching, and provider-limit updates.

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::sync::atomic::Ordering;
use std::time::Duration;

use clarp_kernel::conversation::LimitsSaid;
use clarp_kernel::quota::{self, Shown, Tool};
use serde_json::{Value, json};

use super::rollout::{Named, completed_at, drawn, taken, written_in};
use super::{
    CLAUDE, CODEX, Desk, Ending, KIND, LoginAccount, LoginProof, Looked, Pooled, SAID_BY_CLAUDE,
    SEEN_IN, Said, UsedUp, With, agy_in_use, claude_said, codex_said, seat_failover,
};

impl Desk {
    fn login_proof(&self, tool: &str, stamp: [u8; 32], now: i64) -> Option<(i64, LoginProof)> {
        self.verified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .proof(tool, stamp, now)
    }

    /// A verification is for one exact credential and can be shared with usage refreshes.
    pub(crate) fn login_result(&self, tool: &str, stamp: [u8; 32], now: i64) -> Option<bool> {
        self.verified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .result(tool, stamp, now)
    }

    fn keep_verification(&self, tool: &str, stamp: [u8; 32], at: i64, proof: LoginProof) {
        self.verified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keep(tool, stamp, at, proof);
    }

    fn keep_usage_verification(&self, tool: &str, stamp: [u8; 32], at: i64, valid: bool) {
        self.verified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keep_usage(tool, stamp, at, valid);
    }

    pub(crate) async fn verify_login(
        &self,
        app: &crate::edge::App,
        tool: &'static str,
        home: &Path,
        stamp: [u8; 32],
        describe: impl Future<Output = LoginAccount>,
    ) -> Option<LoginAccount> {
        let cached = |now| self.login_proof(tool, stamp, now);
        match cached(app.clock.now_ms()) {
            Some((_, LoginProof::Described(account))) => return Some(account),
            Some((_, LoginProof::Failed)) => return None,
            _ => {}
        }
        let _one = self.refresh.lock().await;
        let now = app.clock.now_ms();
        let at = match cached(now) {
            Some((_, LoginProof::Described(account))) => return Some(account),
            Some((_, LoginProof::Failed)) => return None,
            Some((at, LoginProof::Verified)) => Some(at),
            None => None,
        };
        let _login = crate::pool::Service::use_login(app, tool).await.ok()?;
        let file = clarp_backend::by_id(tool)?.login_file(home)?;
        let current = || crate::logins::digest(&file) == Some(stamp);
        if !current() {
            return None;
        }
        let at = if let Some(at) = at {
            at
        } else {
            let provider = crate::usage_provider::Provider {
                loopback: app.config.usage_loopback,
            };
            let valid = provider.ask(tool, home, now, Some(stamp)).await.is_some();
            if !current() {
                return None;
            }
            let at = app.clock.now_ms();
            if !valid {
                self.keep_verification(tool, stamp, at, LoginProof::Failed);
                return None;
            }
            at
        };
        let account = describe.await;
        if !current() {
            return None;
        }
        self.keep_verification(tool, stamp, at, LoginProof::Described(account.clone()));
        Some(account)
    }

    /// Monotonic revision bumped on every quota observation update.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Whether at least one provider quota observation has already been recorded.
    pub async fn has_observations(&self, app: &crate::edge::App, home: &Path) -> bool {
        let with = With::of(app, home);
        let mut known = self.known.lock().await;
        if known
            .standing(with.fleet)
            .await
            .is_some_and(|kept| kept.seen_at_ms().is_some())
        {
            return true;
        }
        if known
            .of(with.fleet, CODEX)
            .await
            .is_some_and(|kept| kept.seen_at_ms().is_some())
        {
            return true;
        }
        drop(known);
        self.agy_read(with).await["at"].as_i64().is_some()
    }

    /// Triggers at most one non-blocking background quota refresh so steady-state
    /// `GET /backend-usage` requests serve cached data immediately without stalling 1-4s.
    pub fn trigger_background_refresh(&self, app: crate::edge::App, home: PathBuf) {
        if self
            .refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        tokio::spawn(async move {
            struct Reset(Arc<Desk>);
            impl Drop for Reset {
                fn drop(&mut self) {
                    self.0.refresh_in_flight.store(false, Ordering::Release);
                }
            }
            let _guard = Reset(Arc::clone(&app.limits));
            let _ = app.limits.refresh(&app, &home, false).await;
        });
    }

    pub async fn refresh(&self, app: &crate::edge::App, home: &Path, force: bool) -> Vec<Value> {
        let _one = self.refresh.lock().await;
        let provider = crate::usage_provider::Provider {
            loopback: app.config.usage_loopback,
        };
        let mut events = Vec::new();
        for name in [CLAUDE, CODEX, "agy"] {
            let with = With::of(app, home);
            let mut known = self.known.lock().await;
            let instance = format!("{}:{name}", with.server_id);
            let tool = Tool {
                provider: name,
                instance: &instance,
            };
            let stamp = || {
                clarp_backend::by_id(name)?
                    .login_file(home)
                    .and_then(|file| crate::logins::digest(&file))
            };
            let before = stamp();
            let account = if name == CLAUDE {
                known.claude_account(with, true).await
            } else {
                None
            };
            let login = if name == CODEX {
                known.login(with, name, true).await
            } else {
                None
            };
            let due = match name {
                CLAUDE => {
                    let Some(kept) = known.standing(with.fleet).await else {
                        continue;
                    };
                    kept.refresh_due(
                        account.as_deref(),
                        self.last_failure(with, CLAUDE).await,
                        with.now_ms,
                    )
                }
                CODEX => {
                    let Some(kept) = known.of(with.fleet, name).await else {
                        continue;
                    };
                    kept.refresh_due(login.as_ref().map(Named::login), with.now_ms)
                }
                _ => {
                    if !crate::logins::installed(&clarp_backend::program("agy").unwrap_or_default())
                    {
                        continue;
                    }
                    let last = self.agy_read(with).await;
                    let attempt = *self
                        .agy_attempt
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    clarp_kernel::usage_ask::due(attempt, with.now_ms)
                        && clarp_kernel::usage_ask::due(last["at"].as_i64(), with.now_ms)
                        && agy_in_use(&app.fleet.directory(), with.now_ms)
                }
            };
            drop(known);
            if !force && !due {
                continue;
            }
            if name == "agy" {
                *self
                    .agy_attempt
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(with.now_ms);
            }
            let Ok(_login) = crate::pool::Service::use_login(app, name).await else {
                continue;
            };
            let answer = provider.ask(name, home, with.now_ms, before).await;
            let with = With::of(app, home);
            let mut known = self.known.lock().await;
            if before != stamp()
                || (name == CODEX
                    && known
                        .login(with, CODEX, false)
                        .await
                        .as_ref()
                        .map(Named::login)
                        != login.as_ref().map(Named::login))
            {
                continue;
            }
            if name == "agy" {
                if let Some(record) = answer {
                    let data = json!({"at":with.now_ms,"groups":record.value});
                    with.fleet
                        .keep_said(KIND, name.into(), Some(data.to_string().into_bytes()))
                        .await;
                    self.version.fetch_add(1, Ordering::Release);
                }
                continue;
            }
            let mut verified = false;
            match name {
                CLAUDE => {
                    if known.claude_account(with, false).await != account {
                        continue;
                    }
                    let Some(mut kept) = known.standing(with.fleet).await else {
                        continue;
                    };
                    if let Some(record) = answer {
                        if kept.seen_at_ms().is_none_or(|at| at <= with.now_ms) {
                            verified = kept.seen(
                                &record.value,
                                account.as_deref(),
                                record.source,
                                with.now_ms,
                            );
                            known.keep_standing(with.fleet, kept.clone()).await;
                        }
                    } else if kept.seen_at_ms().is_none() {
                        with.fleet
                            .keep_said(
                                KIND,
                                "claude-failure".into(),
                                Some(with.now_ms.to_string().into_bytes()),
                            )
                            .await;
                    }
                    self.looked(
                        with,
                        name,
                        claude_said(&kept, tool, account.as_deref(), with.now_ms),
                    );
                }
                _ => {
                    let Some(mut kept) = known.of(with.fleet, name).await else {
                        continue;
                    };
                    let on = login.as_ref().map(Named::login);
                    if let (Some(record), Some(on)) = (answer, on) {
                        let seen = kept.seen(
                            tool,
                            on,
                            &record.value,
                            record.source,
                            with.now_ms,
                            &mut drawn,
                        );
                        let told = seen
                            .into_iter()
                            .filter_map(|event| self.pooled(name, event, with.now_ms));
                        for event in told {
                            with.hub.publish(event.clone(), with.now_ms);
                            events.push(event);
                        }
                        verified = true;
                    } else {
                        kept.refresh_failed(with.now_ms);
                    }
                    known.keep(with.fleet, name, kept.clone()).await;
                    self.looked(with, name, codex_said(&kept, tool, on, with.now_ms));
                }
            }
            if let Some(stamp) = before {
                self.keep_usage_verification(name, stamp, with.now_ms, verified);
            }
        }
        events
    }

    async fn last_failure(&self, with: With<'_>, name: &str) -> Option<i64> {
        let bytes = with
            .fleet
            .kept(KIND, format!("{name}-failure"))
            .await
            .ok()??;
        std::str::from_utf8(&bytes).ok()?.parse().ok()
    }

    async fn agy_read(&self, with: With<'_>) -> Value {
        with.fleet
            .kept(KIND, "agy".into())
            .await
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null)
    }

    pub async fn asked_agy(&self, with: With<'_>) -> Value {
        let kept = self.agy_read(with).await;
        clarp_kernel::usage_ask::agy_provider(
            &format!("{}:agy", with.server_id),
            &kept["groups"],
            kept["at"].as_i64().unwrap_or(0),
            with.now_ms,
        )
    }

    /// A turn of a tool ended, in the tool's own session: what the tool wrote of its
    /// account's limits is read, kept, and what follows from it told, and so is what
    /// follows from how the turn ended. A tool that writes no such record, and a turn that
    /// wrote none, leave the windows as they are.
    pub async fn turn_ended(
        &self,
        with: With<'_>,
        tool: &str,
        session: &str,
        how: Ending,
        said: Option<LimitsSaid>,
    ) {
        if tool == CLAUDE {
            return self.claude_turn_ended(with, how, said).await;
        }
        if tool != CODEX {
            return;
        }
        let read = written_in(with.home, session).await;
        let mut known = self.known.lock().await;
        let Some(before) = known.of(with.fleet, tool).await else {
            return;
        };
        let mut kept = before.clone();
        // The key that logins are named with is drawn with the first thing there is to keep.
        let to_keep = read.is_some() || how == Ending::Refused;
        let on = known.login(with, tool, to_keep).await;
        let login = on.as_ref().map(Named::login);
        let instance = format!("{}:{tool}", with.server_id);
        let of = Tool {
            instance: &instance,
            provider: tool,
        };
        let mut events = Vec::new();
        // When the turn's own word of the windows was written, where it wrote a new one.
        let mut its_word_ms = None;
        if let (Some((snapshot, written_ms)), Some(on)) = (&read, &on)
            && let Some(at_ms) = taken(*written_ms, on.since_ms, kept.seen_at_ms(), with.now_ms)
        {
            events = kept.seen(of, on.login(), snapshot, SEEN_IN, at_ms, &mut drawn);
            its_word_ms = Some(at_ms);
        }
        match how {
            // An account that served a turn to its end was not used up when it did, and a
            // limit of which nothing more was known is over.
            Ending::Completed(at_ms) => {
                let at_ms = completed_at(at_ms, its_word_ms, with.now_ms);
                events.extend(kept.completed(of, login, at_ms, &mut drawn));
            }
            // A turn that failed for a usage limit is a limit, whatever else is known of it.
            Ending::Refused => events.extend(kept.refused(of, login, with.now_ms, &mut drawn)),
            Ending::Otherwise => {}
        }
        if kept != before {
            known.keep(with.fleet, tool, kept.clone()).await;
        }
        let told = events
            .into_iter()
            .filter_map(|event| self.pooled(tool, event, with.now_ms));
        for event in told {
            with.hub.publish(event, with.now_ms);
        }
        self.looked(with, tool, codex_said(&kept, of, login, with.now_ms));
    }

    /// A turn of Claude Code ended: the newest it said of its account's windows in the turn
    /// is kept as the word there is of that account, in the place of the one before, and a
    /// turn that completed is remembered as one the account served.
    async fn claude_turn_ended(&self, with: With<'_>, how: Ending, said: Option<LimitsSaid>) {
        let word = said.map(|said| (clarp_backend::limits::claude(&said.said), said.at_ms));
        let any = |windows: &Value| windows.as_object().is_some_and(|said| !said.is_empty());
        let word = word.filter(|(windows, _)| any(windows));
        let mut known = self.known.lock().await;
        let Some(before) = known.standing(with.fleet).await else {
            return;
        };
        let mut kept = before.clone();
        // The key that accounts are named with is drawn with the first word there is.
        let account = known.claude_account(with, word.is_some()).await;
        if let Some((windows, at_ms)) = &word {
            let at_ms = (*at_ms).min(with.now_ms);
            // Kept once: a Host that starts again tells the last turn of every agent once
            // more, and of two agents' words the newer stands.
            if kept.seen_at_ms().is_none_or(|seen| at_ms > seen) {
                kept.seen(windows, account.as_deref(), SAID_BY_CLAUDE, at_ms);
            }
        }
        if let Ending::Completed(at_ms) = how {
            let its_word_ms = word.as_ref().map(|(_, said)| (*said).min(with.now_ms));
            kept.completed(completed_at(at_ms, its_word_ms, with.now_ms));
        }
        if kept != before {
            known.keep_standing(with.fleet, kept.clone()).await;
        }
        let instance = format!("{}:{CLAUDE}", with.server_id);
        let of = Tool {
            instance: &instance,
            provider: CLAUDE,
        };
        self.looked(
            with,
            CLAUDE,
            claude_said(&kept, of, account.as_deref(), with.now_ms),
        );
    }

    /// What an app's usage screen is shown of Claude, on the account Claude Code is on now.
    pub async fn asked_claude(&self, with: With<'_>) -> Value {
        let mut known = self.known.lock().await;
        let account = known.claude_account(with, false).await;
        let kept = known.standing(with.fleet).await.unwrap_or_default();
        let instance = format!("{}:{CLAUDE}", with.server_id);
        let of = Tool {
            instance: &instance,
            provider: CLAUDE,
        };
        self.looked(
            with,
            CLAUDE,
            claude_said(&kept, of, account.as_deref(), with.now_ms),
        );
        kept.provider(of, account.as_deref(), with.now_ms)
    }

    /// What an app's usage screen is shown of a tool, on the login the tool is on now. A
    /// limit whose window began anew since it was told is told as no longer known, to this
    /// app in the answer and to the others as it is told anything.
    pub async fn asked(&self, with: With<'_>, tool: &str) -> Shown {
        let mut known = self.known.lock().await;
        let on = known.login(with, tool, false).await;
        let before = known.of(with.fleet, tool).await;
        let mut kept = before.clone().unwrap_or_default();
        let instance = format!("{}:{tool}", with.server_id);
        let of = Tool {
            instance: &instance,
            provider: tool,
        };
        let login = on.as_ref().map(Named::login);
        let shown = kept.asked(of, login, with.now_ms, &mut drawn);
        // Written back where it changed, and never over what could not be read.
        if before.is_some_and(|before| before != kept) {
            known.keep(with.fleet, tool, kept.clone()).await;
        }
        for event in &shown.events {
            with.hub.publish(event.clone(), with.now_ms);
        }
        self.looked(with, tool, codex_said(&kept, of, login, with.now_ms));
        shown
    }

    /// Which accounts are used up and which near a limit now: looked at afresh, tool by tool.
    pub async fn used_up(&self, with: With<'_>) -> Looked {
        let mut known = self.known.lock().await;
        let on = known.login(with, CODEX, false).await;
        let kept = known.of(with.fleet, CODEX).await.unwrap_or_default();
        let instance = format!("{}:{CODEX}", with.server_id);
        let of = Tool {
            instance: &instance,
            provider: CODEX,
        };
        let login = on.as_ref().map(Named::login);
        self.looked(with, CODEX, codex_said(&kept, of, login, with.now_ms));
        let account = known.claude_account(with, false).await;
        let kept = known.standing(with.fleet).await.unwrap_or_default();
        let instance = format!("{}:{CLAUDE}", with.server_id);
        let of = Tool {
            instance: &instance,
            provider: CLAUDE,
        };
        self.looked(
            with,
            CLAUDE,
            claude_said(&kept, of, account.as_deref(), with.now_ms),
        )
    }

    /// Remembers whether a tool's account is used up or near a limit now (`said`: what an
    /// agent's row says of it then). Where an app would show another thing of it than at the
    /// last look (used up or near, which window, until when, near by how many whole percent),
    /// the apps are told to read their agents' rows again. The first look at a tool tells
    /// nothing: nothing is known to have changed.
    fn looked(&self, with: With<'_>, tool: &str, (used_up, near, meter): Said) -> Looked {
        self.version.fetch_add(1, Ordering::Release);
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let (before, looked_at) = last.get_or_insert_with(Default::default);
        let keep = |of: &Arc<UsedUp>, said: Option<Value>| {
            let mut all: UsedUp = of.as_ref().clone();
            match said {
                Some(said) => all.insert(tool.to_string(), said),
                None => all.remove(tool),
            };
            Arc::new(all)
        };
        let all = Looked {
            used_up: keep(&before.used_up, used_up),
            near: keep(&before.near, near),
            meter: keep(&before.meter, meter),
        };
        let first_look = !looked_at.iter().any(|at| at == tool);
        if first_look {
            looked_at.push(tool.to_string());
        }
        let changed = !first_look
            && clarp_quota::shown_signature(before, tool, quota::from_text)
                != clarp_quota::shown_signature(&all, tool, quota::from_text);
        *before = all.clone();
        let wake = clarp_quota::earliest_reset_wake(&all, with.now_ms, quota::from_text);
        let mut kept = self.wake.lock().unwrap_or_else(PoisonError::into_inner);
        let sooner = wake.is_some_and(|wake| kept.is_none_or(|kept| wake < kept));
        *kept = wake;
        drop(kept);
        drop(last);
        if sooner {
            self.woken.notify_one();
        }
        if changed {
            let again = json!({ "type": "agent-roster", "kind": "backend-quota" });
            with.hub.publish(again, with.now_ms);
        }
        all
    }

    pub(super) fn pooled(&self, tool: &str, event: Value, now_ms: i64) -> Option<Value> {
        let pooled = self.pooled.lock().unwrap_or_else(PoisonError::into_inner);
        let holds = pooled.get(tool).filter(|pooled| now_ms < pooled.until_ms);
        let unknown = clarp_kernel::quota_near::Failover::Unknown;
        let (failover, near, regains) = holds.map_or((unknown, unknown, None), |pooled| {
            (pooled.failover, pooled.near, pooled.regains)
        });
        let seat = pooled.get(tool).and_then(|pooled| pooled.seat.clone());
        drop(pooled);
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let kind = event["kind"].as_str().unwrap_or("").to_string();
        let warning = event["type"] == "provider-limit" && kind == "warning";
        let told = if warning {
            clarp_kernel::quota_near::warning_event(event.clone(), near)
        } else {
            clarp_kernel::quota_near::limit_event(event.clone(), failover, regains)
        };
        held.record_outcome(tool, &kind, event, seat, told.is_some());
        told
    }

    pub(super) fn release(&self, tool: &str, pooled: &Pooled, now_ms: i64) -> Option<Value> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let (event, warning) = held.take_ready(
            tool,
            &pooled.seat,
            seat_failover(pooled.failover),
            seat_failover(pooled.near),
            now_ms,
            quota::from_text,
        )?;
        if warning {
            clarp_kernel::quota_near::warning_event(event, pooled.near)
        } else {
            clarp_kernel::quota_near::limit_event(event, pooled.failover, pooled.regains)
        }
    }

    pub fn shown_reset(&self, tool: &str, resets_at_ms: Option<i64>, now_ms: i64) -> Option<i64> {
        let pooled = self.pooled.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pooled) = pooled.get(tool).filter(|pooled| now_ms < pooled.until_ms) else {
            return resets_at_ms;
        };
        clarp_quota::shown_reset_for_pool(
            seat_failover(pooled.failover),
            pooled.regains,
            resets_at_ms,
        )
    }

    pub(super) fn wake_by(&self, at: Option<i64>, now_ms: i64) {
        let at = at.filter(|at| *at > now_ms);
        let mut kept = self
            .pool_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let sooner = clarp_quota::should_wake_sooner(*kept, at, now_ms);
        *kept = at;
        drop(kept);
        if sooner {
            self.woken.notify_one();
        }
    }

    pub(super) fn may_read(&self, now_ms: i64) -> bool {
        self.read_asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .may_read(now_ms)
    }

    pub(super) fn read_done(&self, fresh: bool) {
        self.read_asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_result(fresh);
    }

    pub(super) fn read_once_for(&self, at: i64) -> bool {
        let mut read_for = self.read_for.lock().unwrap_or_else(PoisonError::into_inner);
        let first = *read_for != Some(at);
        *read_for = Some(at);
        first
    }

    pub(super) fn next_look(&self, now_ms: i64) -> Duration {
        let wake = *self.wake.lock().unwrap_or_else(PoisonError::into_inner);
        let pool_wake = *self
            .pool_wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        clarp_quota::next_look_delay(wake, pool_wake, now_ms)
    }
}
