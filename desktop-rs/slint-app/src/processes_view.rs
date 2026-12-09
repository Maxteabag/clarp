//! An agent's background work (ProcessPopover.qml; the iOS app's
//! AgentProcessesSheet and ProcessDetailView): its jobs and running helpers,
//! a job's output (its log tail, read again every two seconds while it
//! shows) and a stop for either after a confirm. The explorer's badge opens
//! it under the row; a key, Ctrl+K or the vim leader opens it for the
//! selected agent. Opened from Updates it lists every job the Host reports.
//!
//! The keyboard: j/k or the arrows move, Enter opens a job's output or a
//! helper's chat, x or Delete stops (y or Enter confirms), Escape goes back
//! and then closes, giving the keyboard back where it was.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::json::{self, Object};
use serde_json::Value;
use slint::{ComponentHandle, Model, SharedString};

use crate::{App, AppWindow, ProcessHelper, ProcessJob, commands};
use clarp_core::tr;

// i18n-screen: processes

pub const OVERLAY: &str = "processes";

/// Log lines the output shows at once.
const LINES: usize = 18;
/// Seconds between reads of an open job's output (iOS polls as often).
const OUTPUT_EVERY: u32 = 2;

/// What a confirm stops.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Job { id: String, title: String, generation: Option<i64> },
    Helper { session: String, name: String },
}

/// One row of the list, jobs before helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Job(String),
    Helper(String),
}

#[derive(Debug, Default)]
struct Panel {
    /// The agent whose work it lists; "" lists every job (Updates).
    session: String,
    rows: Vec<Row>,
    cursor: usize,
    /// The job whose output shows ("" for the list).
    output: String,
    /// Opened on a job's output (Updates): going back closes it.
    direct: bool,
    /// Log lines scrolled back from the newest.
    back: usize,
    confirm: Option<Target>,
    /// What the last stop of a helper did (jobs keep theirs in the engine).
    note: String,
    /// The helper last stopped (session, name): its Stop line replaces the
    /// note once the Host answers.
    stopped: Option<(String, String)>,
    /// The keyboard map's state it was opened from.
    origin: &'static str,
    ticks: u32,
}

thread_local! {
    static PANEL: RefCell<Panel> = RefCell::new(Panel::default());
    /// Ticks elapsed times and reads an open output while the panel shows.
    static TICK: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn text(object: &Object, key: &str) -> String {
    json::js_string(object.get(key))
}

pub fn is_open(app: &App) -> bool {
    *app.overlay.borrow() == OVERLAY
}

/// The explorer badge: the list under the indicator at (`x`, `y`).
pub fn open_at(app: &App, window: &AppWindow, session: &str, x: f32, y: f32) {
    let bridge = window.global::<crate::ProcessesBridge>();
    bridge.set_centered(false);
    bridge.set_anchor_x(x);
    bridge.set_anchor_y(y);
    open(app, window, session, "");
    // A click gives the keyboard back to the composer, as it always has.
    PANEL.with(|p| p.borrow_mut().origin = "composer");
}

/// A key, Ctrl+K or the vim leader: the selected agent's work, or every
/// job on Updates. Again closes it.
pub fn toggle(app: &App, window: &AppWindow) {
    if is_open(app) {
        commands::close_overlay(app, window);
        return;
    }
    window.global::<crate::ProcessesBridge>().set_centered(true);
    // In the explorer, the row the keyboard is on.
    let cursor = window.get_sidebar_cursor().to_string();
    let session = if window.get_surface() == "updates" {
        String::new()
    } else if commands::context(app, window) == "sidebar" && !cursor.is_empty() {
        cursor
    } else {
        app.engine.borrow().selected_session().to_owned()
    };
    if !session.is_empty() || window.get_surface() == "updates" {
        open(app, window, &session, "");
    }
}

/// An Updates job's Output or Cancel: that job, with every job behind it.
pub fn open_job(app: &App, window: &AppWindow, job_id: &str, stop: bool) {
    window.global::<crate::ProcessesBridge>().set_centered(true);
    open(app, window, "", job_id);
    if stop {
        ask_stop(app, window);
    }
}

fn open(app: &App, window: &AppWindow, session: &str, job: &str) {
    let origin = commands::context(app, window);
    PANEL.with(|p| {
        *p.borrow_mut() = Panel { session: session.to_owned(), output: job.to_owned(), direct: !job.is_empty(), origin, ..Panel::default() };
    });
    commands::open_overlay(app, window, OVERLAY);
    // Titles and heartbeats come from the job list: read it now so the list
    // is never older than the counts beside the badge.
    app.engine.borrow_mut().load_background_jobs();
    if !job.is_empty() {
        app.engine.borrow_mut().load_job_detail(job);
    }
    show(app, window);
    window.invoke_focus_processes();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
        if !is_open(&app) {
            TICK.with(|t| t.borrow_mut().take());
            return;
        }
        let due = PANEL.with(|p| {
            let p = &mut *p.borrow_mut();
            p.ticks += 1;
            (!p.output.is_empty() && p.ticks % OUTPUT_EVERY == 0).then(|| p.output.clone())
        });
        if let Some(job) = due {
            let online = {
                let engine = app.engine.borrow();
                engine.connected() && !engine.outage_active()
            };
            if online {
                app.engine.borrow_mut().load_job_detail(&job);
            }
        }
        show(&app, &window);
    });
    TICK.with(|t| *t.borrow_mut() = Some(timer));
}

/// Ctrl+K opened it: the keyboard goes back where it was before Ctrl+K.
pub fn set_origin(composer: bool) {
    PANEL.with(|p| p.borrow_mut().origin = if composer { "composer" } else { "pane" });
}

/// The panel closed on the chats: the keyboard goes back to the explorer,
/// the chat or the composer it was opened from. False when another place
/// takes it.
pub fn give_back(app: &App, window: &AppWindow) -> bool {
    if window.get_surface() != "chats" {
        return false;
    }
    match PANEL.with(|p| p.borrow().origin) {
        "sidebar" | "search" => window.invoke_focus_sidebar(),
        "pane" => app.focus_transcript(),
        _ => app.focus_composer(),
    }
    true
}

/// The job as the Host last listed it, else as its detail has it.
fn listed_job(engine: &clarp_engine::Engine, id: &str) -> Option<Object> {
    engine
        .background_jobs()
        .iter()
        .filter_map(Value::as_object)
        .find(|j| text(j, "job_id") == id)
        .cloned()
        .or_else(|| engine.job_detail(id).and_then(|d| d.as_ref().ok()).map(|d| json::object(d, "job")).filter(|j| !j.is_empty()))
}

fn active(status: &str) -> bool {
    matches!(status, "queued" | "running" | "active")
}

fn stoppable(job: &Object) -> bool {
    active(&text(job, "status")) && job.get("can_cancel") != Some(&Value::Bool(false))
}

fn job_title(job: &Object) -> String {
    let title = text(job, "title");
    if !title.trim().is_empty() {
        return title;
    }
    if text(job, "kind") == "sub-agent" {
        // i18n: chat list and processes, title of a helper agent that has none of its own (noun)
        tr!("Sub-agent")
    } else {
        // i18n: chat list and processes, title of a background job that has none of its own (noun)
        tr!("Background job")
    }
}

/// A job's status in plain words (the Host's own word for one this app does not know).
pub(crate) fn status_word(status: &str) -> String {
    match status {
        // i18n: processes, a job's status (lowercase, a timer may follow)
        "running" => tr!("job status" => "running"),
        // i18n: processes, a job's status: waiting to start (lowercase)
        "queued" => tr!("job status" => "queued"),
        // i18n: processes, a job's status (lowercase, a timer may follow)
        "active" => tr!("job status" => "active"),
        // i18n: processes, a job's status: finished (lowercase)
        "completed" => tr!("job status" => "completed"),
        // i18n: processes, a job's status (lowercase)
        "failed" => tr!("job status" => "failed"),
        // i18n: processes, a job's status (lowercase)
        "cancelled" => tr!("job status" => "cancelled"),
        // i18n: processes, a job's status: ended by force (lowercase)
        "killed" => tr!("job status" => "killed"),
        // i18n: processes, a job's status the Host does not give (lowercase)
        "" | "unknown" => tr!("job status" => "unknown"),
        other => other.to_owned(),
    }
}

/// "running 3m · ♥ 8s ago", "cancelled after 14m".
fn timing(job: &Object, now: i64) -> String {
    let status = text(job, "status");
    let started = json::integer(job, "started_at");
    let heartbeat = json::integer(job, "heartbeat_at");
    let word = status_word(&status);
    let mut parts = vec![word.clone()];
    if started > 0 {
        let end = if active(&status) { now } else { json::integer(job, "finished_at").max(json::integer(job, "updated_at")).max(started) };
        let elapsed = clarp_core::time_format::compact_duration(end - started);
        parts[0] = if active(&status) {
            // i18n: processes, a running job's status and how long it has run; {0} the status ("running"), {1} the time ("3m")
            tr!("{0} {1}", word, elapsed)
        } else {
            // i18n: processes, a finished job's status and how long it ran; {0} the status ("cancelled"), {1} the time ("14m")
            tr!("{0} after {1}", word, elapsed)
        };
    }
    if active(&status) && heartbeat > 0 {
        parts.push(format!("♥ {}", ago(now - heartbeat)));
    }
    parts.join(" · ")
}

/// "8s ago": how long since a job's last sign of life.
fn ago(ms: i64) -> String {
    // i18n: processes, time since a job's last heartbeat; {} is a short duration ("8s")
    tr!("{} ago", clarp_core::time_format::compact_duration(ms))
}

/// ProcessDetailText.logUnavailable.
fn log_unavailable(reason: &str) -> String {
    match reason {
        // i18n: process output: the job has no log to show
        "no_log" => tr!("This process didn't register a log."),
        // i18n: process output: the log is in a folder Clarp is not allowed to read
        "outside_allowed_roots" | "not_absolute" => tr!("Its log is outside the folders Pod may read."),
        // i18n: process output: the log file was deleted
        "missing" => tr!("Its log file is gone."),
        // i18n: process output: this device is not allowed to read logs
        "forbidden" => tr!("This device may not read process logs."),
        // i18n: process output: the log cannot be read
        "not_a_regular_file" | "unreadable" => tr!("Its log can't be read."),
        // i18n: process output: no log, with the Host's reason code; {} is that code
        other => tr!("No log available ({}).", other),
    }
}

/// The lines of `log` that show, `back` lines up from the newest, and how
/// far back it can go.
fn tail(log: &str, back: usize) -> (Vec<String>, usize) {
    let lines: Vec<&str> = log.trim_end_matches('\n').lines().collect();
    let most = lines.len().saturating_sub(LINES);
    let back = back.min(most);
    let end = lines.len() - back;
    (lines[end.saturating_sub(LINES)..end].iter().map(|l| l.replace('\t', "    ")).collect(), most)
}

/// "10:02:03  running" for each of the timeline's changes, newest last.
fn timeline(detail: &Object) -> Vec<String> {
    json::array(detail, "timeline")
        .iter()
        .filter_map(Value::as_object)
        .map(|entry| {
            let at = chrono::DateTime::from_timestamp_millis(json::integer(entry, "observed_at"))
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                .unwrap_or_default();
            let status = text(entry, "status");
            let what = [if status.is_empty() { status } else { status_word(&status) }, text(entry, "note")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
            format!("{at}  {what}")
        })
        .collect()
}

/// "3 running", or "nothing running".
fn running_count(n: usize) -> String {
    if n == 0 {
        // i18n: processes panel, count beside the title: no job runs
        tr!("nothing running")
    } else {
        // i18n: processes panel, count beside the title: how many jobs run; {n} is the count
        tr!("{n} running" | "{n} running" % n)
    }
}

fn job_row(engine: &clarp_engine::Engine, job: &Object, now: i64, all: bool) -> ProcessJob {
    let id = text(job, "job_id");
    let sub_agent = text(job, "kind") == "sub-agent";
    let kind = match text(job, "kind").as_str() {
        // i18n: processes panel, a background job that watches other work
        "watcher" => tr!("Watcher"),
        // i18n: processes panel, kind of a helper job
        "sub-agent" => tr!("Sub-agent"),
        other => other.to_owned(),
    };
    let status = text(job, "status");
    let owner = if all { engine.chat_name(&text(job, "session")) } else { String::new() };
    let state = if status == "queued" || (all && !status.is_empty()) { status_word(&status) } else { String::new() };
    let detail: Vec<String> = [owner, kind, state, text(job, "detail")].into_iter().filter(|p| !p.is_empty()).collect();
    let started = json::integer(job, "started_at");
    let heartbeat = json::integer(job, "heartbeat_at");
    ProcessJob {
        title: job_title(job).into(),
        detail: detail.join(" · ").into(),
        elapsed: if started > 0 && active(&status) { clarp_core::time_format::compact_duration(now - started).into() } else { SharedString::new() },
        heartbeat: if heartbeat > 0 && active(&status) { ago(now - heartbeat).into() } else { SharedString::new() },
        sub_agent,
        can_stop: stoppable(job),
        outcome: engine.job_outcome(&id).into(),
        id: id.into(),
    }
}

/// Rebuilds the panel from the engine.
pub fn show(app: &App, window: &AppWindow) {
    if !is_open(app) {
        return;
    }
    let engine = app.engine.borrow();
    let now = chrono::Utc::now().timestamp_millis();
    let (session, output) = PANEL.with(|p| (p.borrow().session.clone(), p.borrow().output.clone()));
    let (jobs, helpers, name, count, empty) = if session.is_empty() {
        let jobs: Vec<ProcessJob> = engine.background_jobs().iter().filter_map(Value::as_object).map(|j| job_row(&engine, j, now, true)).collect();
        let running = engine.background_jobs().iter().filter_map(Value::as_object).filter(|j| active(&text(j, "status"))).count();
        let count = running_count(running);
        // i18n: processes panel, empty state of all background jobs
        let empty = if jobs.is_empty() { tr!("No background jobs.") } else { String::new() };
        // i18n: processes panel title when it lists every agent's jobs
        (jobs, Vec::new(), tr!("Background jobs"), count, empty)
    } else {
        let processes = engine.agent_processes(&session).unwrap_or_default();
        let jobs: Vec<ProcessJob> = json::array(&processes, "jobs")
            .iter()
            .filter_map(Value::as_object)
            .map(|row| {
                let id = text(row, "jobId");
                let job = listed_job(&engine, &id).unwrap_or_else(|| row.clone());
                let mut view = job_row(&engine, &job, now, false);
                // The roster's own words for elapsed and heartbeat.
                view.elapsed = text(row, "elapsed").into();
                view.heartbeat = text(row, "heartbeat").into();
                view
            })
            .collect();
        let helpers: Vec<ProcessHelper> = json::array(&processes, "helpers")
            .iter()
            .filter_map(Value::as_object)
            .map(|helper| {
                let status = text(helper, "statusText");
                ProcessHelper {
                    session: text(helper, "session").into(),
                    name: text(helper, "name").into(),
                    // i18n: processes panel, a helper agent's row detail (noun, lowercase); its status may follow after " · "
                    detail: if status.is_empty() { tr!("helper").into() } else { format!("{} · {status}", tr!("helper")).into() },
                }
            })
            .collect();
        let count = |key: &str| json::integer(&processes, key).max(0) as usize;
        let unlisted = count("jobCount").saturating_sub(jobs.len()) + count("runningChildren").saturating_sub(helpers.len());
        let empty = if jobs.is_empty() && helpers.is_empty() && unlisted == 0 {
            // i18n: processes panel, empty state of an agent with no jobs or helpers
            tr!("Nothing running.")
        } else if unlisted > 0 {
            // i18n: processes panel: jobs the Host counts but has not listed yet; {n} is how many
            tr!("{n} more reported by the Host, details not loaded yet." | "{n} more reported by the Host, details not loaded yet." % unlisted)
        } else {
            String::new()
        };
        let total = count("total");
        let count = running_count(total);
        (jobs, helpers, engine.chat_name(&session), count, empty)
    };
    let rows: Vec<Row> = jobs.iter().map(|j| Row::Job(j.id.to_string())).chain(helpers.iter().map(|h| Row::Helper(h.session.to_string()))).collect();
    let (cursor, confirm, note, back) = PANEL.with(|p| {
        let p = &mut *p.borrow_mut();
        // The cursor stays on its row while others come and go.
        let current = p.rows.get(p.cursor).cloned();
        p.cursor = current.and_then(|c| rows.iter().position(|r| *r == c)).unwrap_or(p.cursor).min(rows.len().saturating_sub(1));
        p.rows = rows.clone();
        let note = match &p.stopped {
            Some((stopped, name)) => {
                let said = engine.stop_notice(stopped);
                if said.is_empty() { p.note.clone() } else { format!("{name}: {said}") }
            }
            None => p.note.clone(),
        };
        (p.cursor, p.confirm.clone(), note, p.back)
    });
    let bridge = window.global::<crate::ProcessesBridge>();
    bridge.set_name(name.into());
    bridge.set_count(count.into());
    crate::model_sync::sync_model_rc(&bridge.get_jobs(), jobs, |m| bridge.set_jobs(m));
    crate::model_sync::sync_model_rc(&bridge.get_helpers(), helpers, |m| bridge.set_helpers(m));
    bridge.set_note((if note.is_empty() { empty } else { note }).into());
    bridge.set_cursor(cursor as i32);
    bridge.set_mode(if output.is_empty() { "list".into() } else { "output".into() });
    bridge.set_confirm(match &confirm {
        // i18n: processes panel, confirmation before stopping a job; {} is the job's title
        Some(Target::Job { title, .. }) => tr!("Stop {}? Only this run stops; a newer one is left alone.", title).into(),
        // i18n: processes panel, confirmation before stopping a helper agent; {} is its name
        Some(Target::Helper { name, .. }) => tr!("Stop {}? Its current turn ends; the chat stays.", name).into(),
        None => SharedString::new(),
    });
    if !output.is_empty() {
        let job = listed_job(&engine, &output);
        let detail = engine.job_detail(&output);
        let log = detail.and_then(|d| d.as_ref().ok()).map(|d| json::object(d, "log")).unwrap_or_default();
        let (lines, most) = tail(&text(&log, "text"), back);
        PANEL.with(|p| p.borrow_mut().back = back.min(most));
        let note = match detail {
            // i18n: process output, while the job's log is read
            None => tr!("Reading its output…"),
            // i18n: process output: the job's log could not be read; {} is the reason
            Some(Err(error)) => tr!("Couldn't read its output: {}", error),
            // i18n: process output: the job has written nothing yet
            Some(Ok(_)) if json::boolean(&log, "available") && lines.is_empty() => tr!("Its log is empty so far."),
            Some(Ok(_)) if json::boolean(&log, "available") => String::new(),
            Some(Ok(_)) => log_unavailable(&text(&log, "reason")),
        };
        let progress = detail.and_then(|d| d.as_ref().ok()).map(|d| text(&json::object(d, "progress"), "text")).unwrap_or_default();
        let events = detail.and_then(|d| d.as_ref().ok()).map(timeline).unwrap_or_default();
        let shown = events.len().saturating_sub(4);
        // i18n: chat list and processes, title of a background job that has none of its own (noun)
        bridge.set_output_title(job.as_ref().map(job_title).unwrap_or_else(|| tr!("Background job")).into());
        bridge.set_output_status(job.as_ref().map(|j| timing(j, now)).unwrap_or_default().into());
        bridge.set_output_progress(progress.into());
        crate::model_sync::sync_model_rc(&bridge.get_output_lines(), lines.into_iter().map(SharedString::from).collect(), |m| bridge.set_output_lines(m));
        bridge.set_output_back(back.min(most) as i32);
        crate::model_sync::sync_model_rc(&bridge.get_output_events(), events[shown..].iter().map(|e| SharedString::from(e.as_str())).collect(), |m| bridge.set_output_events(m));
        bridge.set_output_note(note.into());
        bridge.set_output_outcome(engine.job_outcome(&output).into());
        bridge.set_output_stoppable(job.as_ref().is_some_and(stoppable));
        bridge.set_output_owner(job.as_ref().map(|j| engine.chat_name(&text(j, "session"))).unwrap_or_default().into());
    }
    drop(engine);
    bridge.set_hint(hint(window).into());
}

/// The panel's hint line: the keys that work right now.
fn hint(window: &AppWindow) -> String {
    let (output, direct, confirm) = PANEL.with(|p| {
        let p = p.borrow();
        (!p.output.is_empty(), p.direct, p.confirm.is_some())
    });
    // In the hint lines below the keys (y, n, Enter, Esc, j/k, End, x, c) stay as they are.
    if confirm {
        // i18n: processes panel hint line while a stop is asked: y or Enter stops, n or Esc keeps it running
        return tr!("y/Enter stop · n/Esc keep running");
    }
    // i18n: processes panel hint: Esc closes the panel (imperative)
    let close = tr!("Esc close");
    if output {
        let mut parts = vec![
            // i18n: process output hint: j/k scroll the log (imperative)
            tr!("j/k scroll"),
            // i18n: process output hint: End jumps to the newest lines
            tr!("End latest"),
        ];
        if window.global::<crate::ProcessesBridge>().get_output_stoppable() {
            // i18n: processes panel hint: x stops the job (imperative)
            parts.push(tr!("x stop"));
        }
        // i18n: process output hint: c opens the job's chat
        parts.push(tr!("c chat"));
        // i18n: process output hint: Esc goes back to the list (imperative)
        parts.push(if direct { close } else { tr!("Esc back") });
        return parts.join(" · ");
    }
    let bridge = window.global::<crate::ProcessesBridge>();
    let rows = bridge.get_jobs().row_count() + bridge.get_helpers().row_count();
    if rows == 0 {
        return close;
    }
    // i18n: processes panel hint line: j/k move, Enter opens the output, x stops, Esc closes
    tr!("j/k move · Enter open · x stop · Esc close")
}

/// The hints the shortcut bar shows while the panel has the keyboard.
pub fn hints() -> Vec<crate::Hint> {
    let (output, confirm) = PANEL.with(|p| (!p.borrow().output.is_empty(), p.borrow().confirm.is_some()));
    let pairs: Vec<(&str, String)> = if confirm {
        vec![
            // i18n: shortcut bar label: stops the job (imperative verb)
            ("Y", tr!("verb" => "Stop")),
            // i18n: shortcut bar label: leaves the job running (imperative)
            ("N", tr!("Keep running")),
        ]
    } else if output {
        vec![
            // i18n: shortcut bar label: scrolls the log (imperative verb)
            ("J/K", tr!("verb" => "Scroll")),
            // i18n: shortcut bar label: jumps to the newest log lines (adjective used as a short hint)
            ("End", tr!("Latest")),
            // i18n: shortcut bar label: stops the job (imperative verb)
            ("X", tr!("verb" => "Stop")),
            // i18n: shortcut bar label: opens the job's chat (noun)
            ("C", tr!("Chat")),
            // i18n: shortcut bar label: Esc goes back (imperative)
            ("Esc", tr!("verb" => "Back")),
        ]
    } else {
        vec![
            // i18n: shortcut bar label: moves the selection (imperative verb)
            ("J/K", tr!("verb" => "Move")),
            // i18n: shortcut bar label: opens the selected item (imperative verb)
            ("Enter", tr!("verb" => "Open")),
            // i18n: shortcut bar label: stops the job (imperative verb)
            ("X", tr!("verb" => "Stop")),
            // i18n: shortcut bar label: Esc closes the panel (imperative verb)
            ("Esc", tr!("verb" => "Close")),
        ]
    };
    pairs.into_iter().map(|(keys, label)| crate::Hint { keys: keys.into(), label: label.into() }).collect()
}

/// A key while the panel shows; false for one it leaves alone.
pub fn key(app: &Rc<App>, window: &AppWindow, chord: &str) -> bool {
    let (output, confirm) = PANEL.with(|p| (!p.borrow().output.is_empty(), p.borrow().confirm.is_some()));
    let used = if confirm {
        match chord {
            "Return" | "Y" => {
                confirm_stop(app, window);
                crate::pump_now(app);
                true
            }
            "Escape" | "N" => {
                PANEL.with(|p| p.borrow_mut().confirm = None);
                true
            }
            _ => true,
        }
    } else if output {
        match chord {
            "Escape" | "Backspace" | "Left" | "H" => {
                back(app, window);
                true
            }
            "Q" => {
                commands::close_overlay(app, window);
                return true;
            }
            "X" | "Delete" => {
                ask_stop(app, window);
                true
            }
            "C" => {
                open_owner(app, window);
                return true;
            }
            "Up" | "K" => scroll(1),
            "Down" | "J" => scroll(-1),
            "PageUp" => scroll(LINES as i64),
            "PageDown" => scroll(-(LINES as i64)),
            "Home" => scroll(i64::MAX / 2),
            "End" | "Shift+G" => scroll(i64::MIN / 2),
            _ => false,
        }
    } else {
        match chord {
            "Down" | "J" | "Tab" => step(1),
            "Up" | "K" | "Shift+Tab" => step(-1),
            "Home" => step(i64::MIN / 2),
            "End" | "Shift+G" => step(i64::MAX / 2),
            "Return" | "L" | "O" | "Right" => {
                activate(app, window);
                return true;
            }
            "X" | "Delete" => {
                ask_stop(app, window);
                true
            }
            "Escape" | "Q" => {
                commands::close_overlay(app, window);
                return true;
            }
            _ => false,
        }
    };
    if used && is_open(app) {
        show(app, window);
    }
    used
}

fn step(by: i64) -> bool {
    PANEL.with(|p| {
        let p = &mut *p.borrow_mut();
        let last = p.rows.len().saturating_sub(1) as i64;
        p.cursor = (p.cursor as i64).saturating_add(by).clamp(0, last.max(0)) as usize;
    });
    true
}

fn scroll(by: i64) -> bool {
    PANEL.with(|p| {
        let p = &mut *p.borrow_mut();
        // `show` clamps it to the log's length.
        p.back = (p.back as i64).saturating_add(by).max(0) as usize;
    });
    true
}

/// Escape on the output: the list again, or closed when it opened there.
fn back(app: &App, window: &AppWindow) {
    let direct = PANEL.with(|p| p.borrow().direct);
    if direct {
        commands::close_overlay(app, window);
        return;
    }
    PANEL.with(|p| {
        let mut p = p.borrow_mut();
        p.output.clear();
        p.back = 0;
    });
}

/// Enter on a row: a job's output, a helper's chat.
fn activate(app: &Rc<App>, window: &AppWindow) {
    let row = PANEL.with(|p| p.borrow().rows.get(p.borrow().cursor).cloned());
    match row {
        Some(Row::Job(id)) => open_output(app, window, &id),
        Some(Row::Helper(session)) => open_helper(app, window, &session),
        None => {}
    }
}

/// A job row clicked or chosen: its output.
pub fn open_output(app: &App, window: &AppWindow, job_id: &str) {
    if job_id.is_empty() {
        return;
    }
    PANEL.with(|p| {
        let p = &mut *p.borrow_mut();
        if let Some(at) = p.rows.iter().position(|r| *r == Row::Job(job_id.to_owned())) {
            p.cursor = at;
        }
        p.output = job_id.to_owned();
        p.back = 0;
        p.ticks = 0;
    });
    app.engine.borrow_mut().load_job_detail(job_id);
    show(app, window);
}

/// A helper row: its chat opens and the panel closes.
pub fn open_helper(app: &Rc<App>, window: &AppWindow, session: &str) {
    commands::close_overlay(app, window);
    crate::updates_view::open_chat(app, window, session);
}

/// c on a job's output: the chat of the agent that runs it.
fn open_owner(app: &Rc<App>, window: &AppWindow) {
    let output = PANEL.with(|p| p.borrow().output.clone());
    let session = listed_job(&app.engine.borrow(), &output).map(|j| text(&j, "session")).unwrap_or_default();
    if session.is_empty() || app.engine.borrow().roster().find(&session).is_none() {
        return;
    }
    commands::close_overlay(app, window);
    crate::updates_view::open_chat(app, window, &session);
}

/// x: asks before stopping the job on the output, or the row's job or
/// helper.
fn ask_stop(app: &App, window: &AppWindow) {
    let (output, row) = PANEL.with(|p| {
        let p = p.borrow();
        (p.output.clone(), p.rows.get(p.cursor).cloned())
    });
    let row = if output.is_empty() { row } else { Some(Row::Job(output)) };
    let target = {
        let engine = app.engine.borrow();
        match row {
            Some(Row::Job(id)) => listed_job(&engine, &id).filter(stoppable).map(|job| {
                let generation = json::integer(&job, "generation");
                Target::Job { title: job_title(&job), generation: (generation > 0).then_some(generation), id }
            }),
            Some(Row::Helper(session)) => Some(Target::Helper { name: engine.chat_name(&session), session }),
            None => None,
        }
    };
    PANEL.with(|p| p.borrow_mut().confirm = target);
    show(app, window);
}

/// The mouse's Stop on a row.
pub fn ask_stop_row(app: &App, window: &AppWindow, kind: &str, id: &str) {
    let row = if kind == "helper" { Row::Helper(id.to_owned()) } else { Row::Job(id.to_owned()) };
    PANEL.with(|p| {
        let p = &mut *p.borrow_mut();
        if let Some(at) = p.rows.iter().position(|r| *r == row) {
            p.cursor = at;
        }
    });
    ask_stop(app, window);
}

/// The confirm's answer (a key, or its buttons).
pub fn answer(app: &App, window: &AppWindow, stop: bool) {
    if stop {
        confirm_stop(app, window);
    } else {
        PANEL.with(|p| p.borrow_mut().confirm = None);
    }
    show(app, window);
}

fn confirm_stop(app: &App, _window: &AppWindow) {
    let Some(target) = PANEL.with(|p| p.borrow_mut().confirm.take()) else { return };
    match target {
        // The Host fences it to the run shown (`expected_generation`).
        Target::Job { id, generation, .. } => app.engine.borrow_mut().cancel_background_job_run(&id, generation),
        // A helper has no job of its own to cancel: its turn stops (`/stop`).
        Target::Helper { session, name } => {
            app.engine.borrow_mut().stop_session(&session);
            PANEL.with(|p| {
                let p = &mut *p.borrow_mut();
                // i18n: processes panel note after asking a helper agent to stop; {} is its name
                p.note = tr!("Asked {} to stop.", name);
                p.stopped = Some((session, name));
            });
        }
    }
}

/// Returns a live snapshot `(jobs, helpers, running_total)` for `session`
/// (or all Host jobs when `session` is empty) so the docked auxiliary side
/// panel can show background work alongside chat without opening the popover.
pub fn snapshot_for_session(
    engine: &clarp_engine::Engine,
    session: &str,
) -> (Vec<ProcessJob>, Vec<ProcessHelper>, usize) {
    let now = chrono::Utc::now().timestamp_millis();
    if session.is_empty() {
        let jobs: Vec<ProcessJob> = engine
            .background_jobs()
            .iter()
            .filter_map(Value::as_object)
            .map(|j| job_row(engine, j, now, true))
            .collect();
        let running = engine
            .background_jobs()
            .iter()
            .filter_map(Value::as_object)
            .filter(|j| active(&text(j, "status")))
            .count();
        return (jobs, Vec::new(), running);
    }
    let processes = engine.agent_processes(session).unwrap_or_default();
    let mut jobs: Vec<ProcessJob> = json::array(&processes, "jobs")
        .iter()
        .filter_map(Value::as_object)
        .map(|row| {
            let id = text(row, "jobId");
            let job = listed_job(engine, &id).unwrap_or_else(|| row.clone());
            let mut view = job_row(engine, &job, now, false);
            let elapsed = text(row, "elapsed");
            if !elapsed.is_empty() {
                view.elapsed = elapsed.into();
            }
            let heartbeat = text(row, "heartbeat");
            if !heartbeat.is_empty() {
                view.heartbeat = heartbeat.into();
            }
            view
        })
        .collect();
    if jobs.is_empty() {
        // Also surface any listed background jobs belonging to this session
        // even before the roster summary populates them.
        jobs = engine
            .background_jobs()
            .iter()
            .filter_map(Value::as_object)
            .filter(|j| text(j, "session") == session)
            .map(|j| job_row(engine, j, now, false))
            .collect();
    }
    let helpers: Vec<ProcessHelper> = json::array(&processes, "helpers")
        .iter()
        .filter_map(Value::as_object)
        .map(|helper| {
            let status = text(helper, "statusText");
            ProcessHelper {
                session: text(helper, "session").into(),
                name: text(helper, "name").into(),
                detail: if status.is_empty() {
                    tr!("helper").into()
                } else {
                    format!("{} · {status}", tr!("helper")).into()
                },
            }
        })
        .collect();
    let reported_total = json::integer(&processes, "total").max(0) as usize;
    let total = reported_total.max(jobs.len() + helpers.len());
    (jobs, helpers, total)
}

/// Stops a running background job or helper agent directly from the auxiliary
/// panel's Jobs tab.
pub fn stop_direct(app: &App, kind: &str, id: &str) {
    if id.is_empty() {
        return;
    }
    if kind == "helper" {
        app.engine.borrow_mut().stop_session(id);
    } else {
        let generation = {
            let engine = app.engine.borrow();
            listed_job(&engine, id)
                .map(|j| json::integer(&j, "generation"))
                .filter(|g| *g > 0)
        };
        app.engine.borrow_mut().cancel_background_job_run(id, generation);
    }
}

#[cfg(test)]
mod tests {
    use super::{LINES, log_unavailable, tail, timing};
    use serde_json::json;

    #[test]
    fn the_output_shows_the_newest_lines_and_scrolls_back_within_the_log() {
        let log: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let (lines, most) = tail(&log, 0);
        assert_eq!((lines.len(), lines.last().map(String::as_str), most), (LINES, Some("line 30"), 30 - LINES));
        let (lines, _) = tail(&log, 5);
        assert_eq!(lines.last().map(String::as_str), Some("line 25"));
        let (lines, _) = tail(&log, 1000);
        assert_eq!(lines.first().map(String::as_str), Some("line 1"), "it stops at the first line");
        assert_eq!(tail("", 0).0, Vec::<String>::new());
    }

    #[test]
    fn a_job_says_how_long_it_ran_and_why_its_log_is_missing() {
        let running = json!({"status": "running", "started_at": 1_000, "heartbeat_at": 61_000});
        assert_eq!(timing(running.as_object().unwrap(), 181_000), "running 3m · ♥ 2m ago");
        let done = json!({"status": "cancelled", "started_at": 1_000, "updated_at": 841_000});
        assert_eq!(timing(done.as_object().unwrap(), 2_000_000), "cancelled after 14m");
        assert_eq!(log_unavailable("forbidden"), "This device may not read process logs.");
        assert_eq!(log_unavailable("odd"), "No log available (odd).");
    }
}
