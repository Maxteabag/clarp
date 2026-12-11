//! Background saved-profile authentication repair worker for `account-hotseat`.
//!
//! Runs at most one serialized `claude-login repair` invocation outside the main seat-switching
//! loop so normal account switching is never blocked. Persists all state transitions in
//! `Kept.repair` (`fleet.db`), enforces strict `clarp.claude-login-repair/1` output validation,
//! and triggers a fresh `hotseat list --json` refresh after a confirmed repair.

pub(crate) mod ledger;
pub(crate) mod policy;
#[cfg(test)]
mod tests;

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use clarp_kernel::seat_switch::Seat;
use serde_json::Value;
use tokio::io::AsyncReadExt as _;

use crate::edge::App;
use crate::seats::{BUSY_APART, BUSY_TRIES, KEPT, KIND};

pub use ledger::{ControllerId, RepairClaim, RepairLedger, RepairPhase};
pub use policy::{RepairCode, RepairProfile, RepairReceipt};

/// External program invoked for saved-profile repair, registered with `tests/host/sealed.rs`
/// so test Hosts never invoke the machine's live `claude-login`.
pub const PROGRAM: (&str, &str, &str) = (
    "claude-login",
    "CLARP_CLAUDE_LOGIN_PROGRAM",
    "claude-login",
);

const ROLE: &str = "account-hotseat";
/// Hard operational envelope: 120s primitive deadline + 10s cleanup + 5s margin.
const REPAIR_TIMEOUT: Duration = Duration::from_secs(135);
/// Grace period after SIGTERM before SIGKILL when terminating a timed-out or cancelled child.
const TERM_GRACE: Duration = Duration::from_secs(6);

/// Single-slot concurrency gate owned by `seats::Desk`.
#[derive(Default)]
pub(crate) struct Slot {
    in_flight: Arc<StdMutex<Option<Vec<String>>>>,
}

pub(crate) struct SlotGuard {
    in_flight: Arc<StdMutex<Option<Vec<String>>>>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        *self.in_flight.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl Slot {
    pub(crate) fn try_claim(&self, aliases: Vec<String>) -> Option<SlotGuard> {
        let mut held = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
        if held.is_some() {
            return None;
        }
        *held = Some(aliases);
        Some(SlotGuard {
            in_flight: Arc::clone(&self.in_flight),
        })
    }

    pub(crate) fn in_flight(&self) -> Vec<String> {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_default()
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

/// Verifies default-root Linux repair preconditions (`HOME/.claude/profiles` without custom
/// `CLAUDE_CONFIG_DIR` or symlinked profile roots).
pub(crate) fn default_root_supported() -> Result<(), &'static str> {
    if !cfg!(target_os = "linux") {
        return Err("unsupported_root");
    }
    let home = crate::config::home();
    let expected = normalize_path(&home.join(".claude"));
    if let Some(configured) = std::env::var_os("CLAUDE_CONFIG_DIR")
        && !configured.is_empty()
        && normalize_path(&PathBuf::from(configured)) != expected
    {
        return Err("unsupported_root");
    }
    let profiles = expected.join("profiles");
    if !is_real_dir(&expected) || !is_real_dir(&profiles) {
        return Err("unsupported_root");
    }
    Ok(())
}

fn controller_identity() -> Result<ControllerId, &'static str> {
    let pid = std::process::id();
    let token = crate::process::start_token(pid);
    if token.is_empty() {
        return Err("controller_unverifiable");
    }
    Ok(ControllerId { pid, token })
}

fn controller_ended(previous: &ControllerId) -> bool {
    let current = crate::process::start_token(previous.pid);
    if !current.is_empty() {
        if current != previous.token {
            return true;
        }
        return !crate::process::is_alive(previous.pid, &previous.token);
    }
    let Ok(raw) = i32::try_from(previous.pid) else {
        return false;
    };
    matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

fn repair_program() -> OsString {
    std::env::var_os(PROGRAM.1).unwrap_or_else(|| OsString::from(PROGRAM.2))
}

async fn terminate_group(pid: Option<u32>, child: &mut tokio::process::Child, grace: Duration) {
    if let Some(raw) = pid.and_then(|p| i32::try_from(p).ok()) {
        let pgid = nix::unistd::Pid::from_raw(raw);
        let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGTERM);
        if tokio::time::timeout(grace, child.wait()).await.is_ok() {
            return;
        }
        let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL);
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Runs `claude-login repair <alias> --expected-email <email> --expected-org <org> --json`
/// in an isolated process group, enforcing output size and timeout ceilings and strict JSON parsing.
pub(crate) async fn invoke_repair<F, Fut>(
    program: &OsStr,
    profile: &RepairProfile,
    timeout: Duration,
    term_grace: Duration,
    on_started: F,
) -> RepairReceipt
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut cmd = crate::child::asynchronous(program);
    cmd.args([
        "repair",
        &profile.alias,
        "--expected-email",
        &profile.email,
        "--expected-org",
        &profile.org_uuid,
        "--json",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .process_group(0)
    .kill_on_drop(true);

    let mut tries = 0;
    let mut child = loop {
        match cmd.spawn() {
            Ok(child) => break child,
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < BUSY_TRIES =>
            {
                tries += 1;
                tokio::time::sleep(BUSY_APART).await;
            }
            Err(err) => {
                // If the binary was never found, no child process could have run.
                let cleanup_confirmed = err.kind() == std::io::ErrorKind::NotFound;
                return RepairReceipt {
                    code: RepairCode::TransientFailure,
                    detail_code: "controller_failed".to_string(),
                    cleanup_confirmed,
                };
            }
        }
    };

    let pid = child.id();
    if !on_started().await {
        terminate_group(pid, &mut child, term_grace).await;
        return RepairReceipt {
            code: RepairCode::Interrupted,
            detail_code: "interrupted".to_string(),
            cleanup_confirmed: false,
        };
    }

    let stdout = child.stdout.take();
    let max_read = (policy::OUTPUT_BYTES + 1) as u64;
    let read_and_wait = async {
        let mut bytes = Vec::new();
        if let Some(out) = stdout {
            let _ = out.take(max_read).read_to_end(&mut bytes).await;
        }
        if bytes.len() > policy::OUTPUT_BYTES {
            return Err("overflow");
        }
        match child.wait().await {
            Ok(status) => Ok((status, bytes)),
            Err(_) => Err("wait_failed"),
        }
    };

    match tokio::time::timeout(timeout, read_and_wait).await {
        Ok(Ok((status, bytes))) => {
            if !status.success() {
                return RepairReceipt {
                    code: RepairCode::TransientFailure,
                    detail_code: "child_failed".to_string(),
                    cleanup_confirmed: false,
                };
            }
            match policy::parse_repair_receipt(&bytes) {
                Ok(receipt) => receipt,
                Err(_) => RepairReceipt {
                    code: RepairCode::TransientFailure,
                    detail_code: "invalid_child_outcome".to_string(),
                    cleanup_confirmed: false,
                },
            }
        }
        Ok(Err("overflow")) => {
            terminate_group(pid, &mut child, term_grace).await;
            RepairReceipt {
                code: RepairCode::TransientFailure,
                detail_code: "invalid_child_outcome".to_string(),
                cleanup_confirmed: false,
            }
        }
        Ok(Err(_)) => {
            terminate_group(pid, &mut child, term_grace).await;
            RepairReceipt {
                code: RepairCode::TransientFailure,
                detail_code: "controller_failed".to_string(),
                cleanup_confirmed: false,
            }
        }
        Err(_) => {
            terminate_group(pid, &mut child, term_grace).await;
            RepairReceipt {
                code: RepairCode::TransientFailure,
                detail_code: "timeout".to_string(),
                cleanup_confirmed: false,
            }
        }
    }
}

async fn owner_allows_repair(app: &App, janitor_id: &str, generation: u64) -> bool {
    let paused = app
        .fleet
        .directory()
        .janitor(janitor_id)
        .is_none_or(|member| member.agent.view().status.paused);
    if paused {
        return false;
    }
    app.janitors
        .read(app, |book, world, _| {
            let resolved = book.resolve(ROLE, None, world).ok().flatten();
            if resolved.as_deref() != Some(janitor_id) {
                return false;
            }
            let Some(config) = book.configs.get(janitor_id) else {
                return false;
            };
            if !config.enabled || config.generation != generation {
                return false;
            }
            clarp_kernel::janitors::option_values(ROLE, Some(&Value::Object(config.options.clone())))
                .ok()
                .and_then(|opts| opts.get("auto_repair_auth").cloned())
                == Some(Value::Bool(true))
        })
        .await
        .unwrap_or(false)
}

async fn persist_kept(app: &App, kept: &crate::seats::Kept) {
    if let Ok(data) = serde_json::to_vec(kept) {
        app.fleet.keep_said(KIND, KEPT.into(), Some(data)).await;
    }
}

/// Context for reconciling and quarantining Claude seats during a scheduled switcher check.
pub(super) struct Reconcile<'a> {
    pub payload: &'a Value,
    pub requested_model: &'a str,
    pub read_started_ms: i64,
    pub enabled: bool,
    pub automatic_mode: bool,
    pub pre_in_flight: &'a [String],
}

/// Applies repair verification and quarantine during a scheduled Claude check.
/// Returns closed-count preview text when `enabled` is true.
pub(super) async fn reconcile_accounts(
    app: &App,
    accounts: &mut [Seat],
    ctx: &Reconcile<'_>,
) -> String {
    let now = app.clock.now_ms();
    let mut preview = String::new();
    let mut state = app.seats.state.lock().await;
    if let Some(kept) = state.kept(app).await {
        if ctx.enabled {
            match kept.repair.verify_and_quarantine(
                &kept.seats,
                accounts,
                ctx.payload,
                ctx.requested_model,
                ctx.read_started_ms,
                now,
            ) {
                Ok(changed) => {
                    if changed {
                        persist_kept(app, kept).await;
                    }
                    preview = kept.repair.preview();
                }
                Err(code) => {
                    eprintln!("clarp-host: claude auth repair state unavailable: code={code}");
                    for seat in accounts.iter_mut() {
                        if !seat.active {
                            seat.remaining = None;
                            seat.secondary = None;
                        }
                    }
                    preview = "Auth repair: state unavailable".to_string();
                }
            }
        } else if ctx.automatic_mode
            && let Err(code) = kept.repair.quarantine_readonly(&kept.seats, accounts, now)
        {
            eprintln!("clarp-host: claude auth repair quarantine unavailable: code={code}");
            for seat in accounts.iter_mut() {
                if !seat.active {
                    seat.remaining = None;
                    seat.secondary = None;
                }
            }
        }
    }
    drop(state);
    if ctx.automatic_mode {
        RepairLedger::withhold_aliases(accounts, ctx.pre_in_flight);
        let current_in_flight = app.seats.repair.in_flight();
        RepairLedger::withhold_aliases(accounts, &current_in_flight);
    }
    preview
}

/// Offers eligible inactive saved Claude profiles from a completed scheduled read to the
/// serialized background repair worker. Never blocks the caller.
pub(super) fn offer(
    app: &App,
    janitor_id: &str,
    generation: u64,
    run_id: &str,
    payload: &Value,
) {
    let candidates = policy::repair_candidates(payload);
    if candidates.is_empty() {
        return;
    }
    let aliases: Vec<String> = candidates.iter().map(|c| c.alias.clone()).collect();
    let Some(guard) = app.seats.repair.try_claim(aliases) else {
        return;
    };
    let app = app.clone();
    let janitor_id = janitor_id.to_string();
    let run_id = run_id.to_string();
    tokio::spawn(async move {
        let _guard = guard;
        run_worker(app, janitor_id, generation, run_id, candidates).await;
    });
}

async fn run_worker(
    app: App,
    janitor_id: String,
    generation: u64,
    run_id: String,
    candidates: Vec<RepairProfile>,
) {
    if let Err(code) = default_root_supported() {
        eprintln!("clarp-host: claude auth repair skipped: code={code}");
        return;
    }
    let controller = match controller_identity() {
        Ok(id) => id,
        Err(code) => {
            eprintln!("clarp-host: claude auth repair skipped: code={code}");
            return;
        }
    };
    if !owner_allows_repair(&app, &janitor_id, generation).await {
        return;
    }

    let mut chosen: Option<(RepairProfile, RepairClaim)> = None;
    {
        let now = app.clock.now_ms();
        let mut state = app.seats.state.lock().await;
        let Some(kept) = state.kept(&app).await else {
            return;
        };
        for candidate in candidates {
            let nonce = crate::ids::hex(16);
            match kept.repair.reserve(
                &kept.seats,
                &candidate,
                &janitor_id,
                generation,
                &run_id,
                nonce,
                controller.clone(),
                controller_ended,
                now,
            ) {
                Ok(Some(claim)) => {
                    persist_kept(&app, kept).await;
                    chosen = Some((candidate, claim));
                    break;
                }
                Ok(None) => continue,
                Err(code) => {
                    eprintln!("clarp-host: claude auth repair admission refused: code={code}");
                    return;
                }
            }
        }
    }
    let Some((profile, claim)) = chosen else {
        return;
    };

    if !owner_allows_repair(&app, &janitor_id, generation).await {
        settle(
            &app,
            &claim,
            &controller,
            RepairCode::Interrupted,
            true,
            false,
        )
        .await;
        return;
    }

    let spawn_pending = {
        let now = app.clock.now_ms();
        let mut state = app.seats.state.lock().await;
        match state.kept(&app).await {
            Some(kept) => match kept.repair.advance_phase(
                &kept.seats,
                &claim,
                &controller,
                RepairPhase::SpawnPending,
                now,
            ) {
                Ok(true) => {
                    persist_kept(&app, kept).await;
                    true
                }
                _ => false,
            },
            None => false,
        }
    };
    if !spawn_pending {
        settle(
            &app,
            &claim,
            &controller,
            RepairCode::Interrupted,
            true,
            false,
        )
        .await;
        return;
    }

    let program = repair_program();
    let app_for_start = app.clone();
    let claim_for_start = claim.clone();
    let controller_for_start = controller.clone();
    let janitor_for_start = janitor_id.clone();
    let receipt = invoke_repair(&program, &profile, REPAIR_TIMEOUT, TERM_GRACE, || async {
        if !owner_allows_repair(&app_for_start, &janitor_for_start, generation).await {
            return false;
        }
        let now = app_for_start.clock.now_ms();
        let mut state = app_for_start.seats.state.lock().await;
        let Some(kept) = state.kept(&app_for_start).await else {
            return false;
        };
        match kept.repair.advance_phase(
            &kept.seats,
            &claim_for_start,
            &controller_for_start,
            RepairPhase::Running,
            now,
        ) {
            Ok(true) => {
                persist_kept(&app_for_start, kept).await;
                true
            }
            _ => false,
        }
    })
    .await;

    let owner_current = owner_allows_repair(&app, &janitor_id, generation).await;
    settle(
        &app,
        &claim,
        &controller,
        receipt.code,
        receipt.cleanup_confirmed,
        owner_current,
    )
    .await;

    eprintln!(
        "clarp-host: claude auth repair finished: reason={} code={} detail={} cleanup_confirmed={}",
        profile.reason.as_str(),
        receipt.code.as_str(),
        receipt.detail_code,
        receipt.cleanup_confirmed
    );

    if !owner_current {
        return;
    }
    match receipt.code {
        RepairCode::NeedsUser | RepairCode::IdentityMismatch => {
            notify_attention(&app, &janitor_id, receipt.code, app.clock.now_ms());
        }
        RepairCode::Repaired if receipt.cleanup_confirmed => {
            refresh_after_repair(&app, &janitor_id, generation).await;
        }
        _ => {
            crate::janitors::changed(&app);
        }
    }
}

async fn settle(
    app: &App,
    claim: &RepairClaim,
    controller: &ControllerId,
    code: RepairCode,
    cleanup_confirmed: bool,
    owner_current: bool,
) {
    let now = app.clock.now_ms();
    let mut state = app.seats.state.lock().await;
    if let Some(kept) = state.kept(app).await {
        match kept.repair.finish(
            &kept.seats,
            claim,
            controller,
            code,
            cleanup_confirmed,
            owner_current,
            now,
        ) {
            Ok(true) => persist_kept(app, kept).await,
            Ok(false) => {}
            Err(why) => {
                eprintln!("clarp-host: claude auth repair settlement failed: code={why}");
            }
        }
    }
}

fn notify_attention(app: &App, janitor_id: &str, code: RepairCode, now: i64) {
    let text = match code {
        RepairCode::NeedsUser => {
            "Claude auth repair requires manual sign-in (needs_user)."
        }
        RepairCode::IdentityMismatch => {
            "Claude auth repair stopped: saved profile identity mismatch (identity_mismatch)."
        }
        _ => return,
    };
    if let Some(member) = app.fleet.directory().janitor(janitor_id) {
        app.pusher.turn_done(crate::pusher::TurnDone {
            order: crate::pusher::observe_order(app.clock.as_ref()),
            badge: false,
            unread: false,
            session: member.record.session.clone(),
            persona: member.record.persona.clone(),
            agent_id: member.record.agent_id.clone(),
            notification_id: format!("hotseat-auth-repair-{}-{now}", code.as_str()),
            preview: text.to_string(),
            needs_response: false,
            event: clarp_kernel::notify_events::Event::Account,
            ..crate::pusher::TurnDone::default()
        });
    }
    crate::janitors::changed(app);
}

async fn refresh_after_repair(app: &App, janitor_id: &str, generation: u64) {
    let read_started_ms = app.clock.now_ms();
    let Ok(body) = app.seats.command(&["list", "--json"], 60, None, false).await else {
        return;
    };
    let now = app.clock.now_ms();
    let default_model = crate::models::default_for(app, "claude")
        .await
        .unwrap_or_default();
    let still_enabled = owner_allows_repair(app, janitor_id, generation).await;
    let mut state = app.seats.state.lock().await;
    if let Some(kept) = state.kept(app).await {
        kept.seats.read("claude", &body, now);
        kept.desk.absorb("claude", &body, now);
        if let Some(last) = kept.last_switch.get("claude")
            && last["at"].as_i64().is_some_and(|at| at >= now)
            && let Some(target) = last["to"].as_str()
        {
            kept.desk.mark_active("claude", target);
            kept.seats.mark_active("claude", target);
        }
        if still_enabled {
            let mut parsed = clarp_kernel::seat_switch::parse("claude", &body);
            let _ = kept.repair.verify_and_quarantine(
                &kept.seats,
                &mut parsed,
                &body,
                &default_model,
                read_started_ms,
                now,
            );
        }
        persist_kept(app, kept).await;
    }
    drop(state);
    crate::quota::look_again(app).await;
    app.seats.wake();
    crate::janitors::changed(app);
}
