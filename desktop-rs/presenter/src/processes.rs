//! Pure headless presenter for Background Processes & Helper Agents.

use clarp_core::json::{self, Object};
use clarp_core::tr;
use serde_json::Value;

use crate::ports::{Presenter, ProcessesDataPort};

// i18n-screen: processes

/// Log lines the output viewer shows at once.
pub const OUTPUT_LINES: usize = 18;

/// What a stop confirmation targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessTarget {
    Job {
        id: String,
        title: String,
        generation: Option<i64>,
    },
    Helper {
        session: String,
        name: String,
    },
}

/// One row of the processes list, jobs before helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessRow {
    Job(String),
    Helper(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessJobVm {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub elapsed: String,
    pub heartbeat: String,
    pub sub_agent: bool,
    pub can_stop: bool,
    pub outcome: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessHelperVm {
    pub session: String,
    pub name: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessOutputVm {
    pub title: String,
    pub status: String,
    pub progress: String,
    pub lines: Vec<String>,
    pub back: usize,
    pub events: Vec<String>,
    pub note: String,
    pub outcome: String,
    pub stoppable: bool,
    pub owner: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessesListVm {
    pub jobs: Vec<ProcessJobVm>,
    pub helpers: Vec<ProcessHelperVm>,
    pub name: String,
    pub count: String,
    pub empty: String,
    pub rows: Vec<ProcessRow>,
}

/// Stateless presenter projecting [`ProcessesListVm`] from a [`ProcessesDataPort`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessesPresenter;

impl<'a, P: ProcessesDataPort + ?Sized> Presenter<(&'a P, &'a str, i64), ProcessesListVm>
    for ProcessesPresenter
{
    fn project(&self, (port, session, now_ms): (&'a P, &'a str, i64)) -> ProcessesListVm {
        project_processes_list(port, session, now_ms)
    }
}

fn text(object: &Object, key: &str) -> String {
    json::js_string(object.get(key))
}

pub fn is_active_job(status: &str) -> bool {
    matches!(status, "queued" | "running" | "active")
}

pub fn is_stoppable_job(job: &Object) -> bool {
    is_active_job(&text(job, "status")) && job.get("can_cancel") != Some(&Value::Bool(false))
}

pub fn job_title(job: &Object) -> String {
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
pub fn status_word(status: &str) -> String {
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

/// "8s ago": how long since a job's last sign of life.
pub fn format_ago(ms: i64) -> String {
    // i18n: processes, time since a job's last heartbeat; {} is a short duration ("8s")
    tr!("{} ago", clarp_core::time_format::compact_duration(ms))
}

/// "running 3m · ♥ 8s ago", "cancelled after 14m".
pub fn job_timing(job: &Object, now: i64) -> String {
    let status = text(job, "status");
    let started = json::integer(job, "started_at");
    let heartbeat = json::integer(job, "heartbeat_at");
    let word = status_word(&status);
    let mut parts = vec![word.clone()];
    if started > 0 {
        let end = if is_active_job(&status) {
            now
        } else {
            json::integer(job, "finished_at")
                .max(json::integer(job, "updated_at"))
                .max(started)
        };
        let elapsed = clarp_core::time_format::compact_duration(end - started);
        parts[0] = if is_active_job(&status) {
            // i18n: processes, a running job's status and how long it has run; {0} the status ("running"), {1} the time ("3m")
            tr!("{0} {1}", word, elapsed)
        } else {
            // i18n: processes, a finished job's status and how long it ran; {0} the status ("cancelled"), {1} the time ("14m")
            tr!("{0} after {1}", word, elapsed)
        };
    }
    if is_active_job(&status) && heartbeat > 0 {
        parts.push(format!("♥ {}", format_ago(now - heartbeat)));
    }
    parts.join(" · ")
}

/// Human-readable reason why a job's log is unavailable.
pub fn log_unavailable_message(reason: &str) -> String {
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

/// The lines of `log` that show, `back` lines up from the newest, and how far back it can go.
pub fn tail_log(log: &str, back: usize) -> (Vec<String>, usize) {
    let lines: Vec<&str> = log.trim_end_matches('\n').lines().collect();
    let most = lines.len().saturating_sub(OUTPUT_LINES);
    let back = back.min(most);
    let end = lines.len() - back;
    (
        lines[end.saturating_sub(OUTPUT_LINES)..end]
            .iter()
            .map(|l| l.replace('\t', "    "))
            .collect(),
        most,
    )
}

/// "10:02:03  running" for each of the timeline's changes, newest last.
pub fn format_timeline(detail: &Object) -> Vec<String> {
    json::array(detail, "timeline")
        .iter()
        .filter_map(Value::as_object)
        .map(|entry| {
            let at = chrono::DateTime::from_timestamp_millis(json::integer(entry, "observed_at"))
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                .unwrap_or_default();
            let status = text(entry, "status");
            let what = [
                if status.is_empty() {
                    status
                } else {
                    status_word(&status)
                },
                text(entry, "note"),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
            format!("{at}  {what}")
        })
        .collect()
}

/// "3 running", or "nothing running".
pub fn format_running_count(n: usize) -> String {
    if n == 0 {
        // i18n: processes panel, count beside the title: no job runs
        tr!("nothing running")
    } else {
        // i18n: processes panel, count beside the title: how many jobs run; {n} is the count
        tr!("{n} running" | "{n} running" % n)
    }
}

/// Looks up a job from the listed background jobs or from its fetched detail.
pub fn listed_job(port: &(impl ProcessesDataPort + ?Sized), id: &str) -> Option<Object> {
    port.background_jobs()
        .iter()
        .filter_map(Value::as_object)
        .find(|j| text(j, "job_id") == id)
        .cloned()
        .or_else(|| {
            port.job_detail(id)
                .and_then(|d| d.as_ref().ok())
                .map(|d| json::object(d, "job"))
                .filter(|j| !j.is_empty())
        })
}

pub fn project_job_row(
    port: &(impl ProcessesDataPort + ?Sized),
    job: &Object,
    now: i64,
    all: bool,
) -> ProcessJobVm {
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
    let owner = if all {
        port.chat_name(&text(job, "session"))
    } else {
        String::new()
    };
    let state = if status == "queued" || (all && !status.is_empty()) {
        status_word(&status)
    } else {
        String::new()
    };
    let detail: Vec<String> = [owner, kind, state, text(job, "detail")]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    let started = json::integer(job, "started_at");
    let heartbeat = json::integer(job, "heartbeat_at");
    ProcessJobVm {
        title: job_title(job),
        detail: detail.join(" · "),
        elapsed: if started > 0 && is_active_job(&status) {
            clarp_core::time_format::compact_duration(now - started)
        } else {
            String::new()
        },
        heartbeat: if heartbeat > 0 && is_active_job(&status) {
            format_ago(now - heartbeat)
        } else {
            String::new()
        },
        sub_agent,
        can_stop: is_stoppable_job(job),
        outcome: port.job_outcome(&id).to_owned(),
        id,
    }
}

/// Projects the processes list (all jobs when `session` is empty, or one agent's jobs + helpers).
pub fn project_processes_list(
    port: &(impl ProcessesDataPort + ?Sized),
    session: &str,
    now_ms: i64,
) -> ProcessesListVm {
    let (jobs, helpers, name, count, empty) = if session.is_empty() {
        let jobs: Vec<ProcessJobVm> = port
            .background_jobs()
            .iter()
            .filter_map(Value::as_object)
            .map(|j| project_job_row(port, j, now_ms, true))
            .collect();
        let running = port
            .background_jobs()
            .iter()
            .filter_map(Value::as_object)
            .filter(|j| is_active_job(&text(j, "status")))
            .count();
        let count = format_running_count(running);
        // i18n: processes panel, empty state of all background jobs
        let empty = if jobs.is_empty() {
            // i18n: Running processes, empty state when no background jobs are present
            tr!("No background jobs.")
        } else {
            String::new()
        };
        // i18n: processes panel title when it lists every agent's jobs
        (jobs, Vec::new(), tr!("Background jobs"), count, empty)
    } else {
        let processes = port.agent_processes(session).unwrap_or_default();
        let jobs: Vec<ProcessJobVm> = json::array(&processes, "jobs")
            .iter()
            .filter_map(Value::as_object)
            .map(|row| {
                let id = text(row, "jobId");
                let job = listed_job(port, &id).unwrap_or_else(|| row.clone());
                let mut view = project_job_row(port, &job, now_ms, false);
                view.elapsed = text(row, "elapsed");
                view.heartbeat = text(row, "heartbeat");
                view
            })
            .collect();
        let helpers: Vec<ProcessHelperVm> = json::array(&processes, "helpers")
            .iter()
            .filter_map(Value::as_object)
            .map(|helper| {
                let status = text(helper, "statusText");
                ProcessHelperVm {
                    session: text(helper, "session"),
                    name: text(helper, "name"),
                    // i18n: processes panel, a helper agent's row detail (noun, lowercase); its status may follow after " · "
                    detail: if status.is_empty() {
                        // i18n: Running processes, secondary label identifying a supporting agent
                        tr!("helper")
                    } else {
                        // i18n: Running processes, secondary label identifying a supporting agent alongside its status
                        format!("{} · {status}", tr!("helper"))
                    },
                }
            })
            .collect();
        let count = |key: &str| json::integer(&processes, key).max(0) as usize;
        let unlisted = count("jobCount").saturating_sub(jobs.len())
            + count("runningChildren").saturating_sub(helpers.len());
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
        (
            jobs,
            helpers,
            port.chat_name(session),
            format_running_count(total),
            empty,
        )
    };
    let rows: Vec<ProcessRow> = jobs
        .iter()
        .map(|j| ProcessRow::Job(j.id.clone()))
        .chain(helpers.iter().map(|h| ProcessRow::Helper(h.session.clone())))
        .collect();
    ProcessesListVm {
        jobs,
        helpers,
        name,
        count,
        empty,
        rows,
    }
}

/// Projects the output viewer for `job_id`.
pub fn project_process_output(
    port: &(impl ProcessesDataPort + ?Sized),
    job_id: &str,
    back: usize,
    now_ms: i64,
) -> ProcessOutputVm {
    let job = listed_job(port, job_id);
    let detail = port.job_detail(job_id);
    let log = detail
        .and_then(|d| d.as_ref().ok())
        .map(|d| json::object(d, "log"))
        .unwrap_or_default();
    let (lines, most) = tail_log(&text(&log, "text"), back);
    let clamped_back = back.min(most);
    let note = match detail {
        // i18n: process output, while the job's log is read
        None => tr!("Reading its output…"),
        // i18n: process output: the job's log could not be read; {} is the reason
        Some(Err(error)) => tr!("Couldn't read its output: {}", error),
        // i18n: process output: the job has written nothing yet
        Some(Ok(_)) if json::boolean(&log, "available") && lines.is_empty() => {
            // i18n: Running processes, placeholder when the selected job has produced no log lines
            tr!("Its log is empty so far.")
        }
        Some(Ok(_)) if json::boolean(&log, "available") => String::new(),
        Some(Ok(_)) => log_unavailable_message(&text(&log, "reason")),
    };
    let progress = detail
        .and_then(|d| d.as_ref().ok())
        .map(|d| text(&json::object(d, "progress"), "text"))
        .unwrap_or_default();
    let events = detail
        .and_then(|d| d.as_ref().ok())
        .map(format_timeline)
        .unwrap_or_default();
    let shown = events.len().saturating_sub(4);
    ProcessOutputVm {
        // i18n: chat list and processes, title of a background job that has none of its own (noun)
        title: job
            .as_ref()
            .map(job_title)
            // i18n: Running processes, fallback title for an unnamed background job
            .unwrap_or_else(|| tr!("Background job")),
        status: job.as_ref().map(|j| job_timing(j, now_ms)).unwrap_or_default(),
        progress,
        lines,
        back: clamped_back,
        events: events[shown..].to_vec(),
        note,
        outcome: port.job_outcome(job_id).to_owned(),
        stoppable: job.as_ref().is_some_and(is_stoppable_job),
        owner: job
            .as_ref()
            .map(|j| port.chat_name(&text(j, "session")))
            .unwrap_or_default(),
    }
}

/// Formats the confirmation prompt for stopping a job or helper.
pub fn confirm_stop_message(target: Option<&ProcessTarget>) -> String {
    match target {
        // i18n: processes panel, confirmation before stopping a job; {} is the job's title
        Some(ProcessTarget::Job { title, .. }) => {
            // i18n: Running processes, confirmation that only the named run will stop
            tr!("Stop {}? Only this run stops; a newer one is left alone.", title)
        }
        // i18n: processes panel, confirmation before stopping a helper agent; {} is its name
        Some(ProcessTarget::Helper { name, .. }) => {
            // i18n: Running processes, confirmation that the named agent will stop working but its conversation remains
            tr!("Stop {}? Its current turn ends; the chat stays.", name)
        }
        None => String::new(),
    }
}

/// Formats the bottom hint line for the processes panel.
pub fn processes_hint_line(
    confirm: bool,
    output: bool,
    direct: bool,
    output_stoppable: bool,
    row_count: usize,
) -> String {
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
        if output_stoppable {
            // i18n: processes panel hint: x stops the job (imperative)
            parts.push(tr!("x stop"));
        }
        // i18n: process output hint: c opens the job's chat
        parts.push(tr!("c chat"));
        // i18n: process output hint: Esc goes back to the list (imperative)
        parts.push(if direct { close } else { tr!("Esc back") });
        return parts.join(" · ");
    }
    if row_count == 0 {
        return close;
    }
    // i18n: processes panel hint line: j/k move, Enter opens the output, x stops, Esc closes
    tr!("j/k move · Enter open · x stop · Esc close")
}

/// Projects shortcut bar pairs for the processes panel.
pub fn processes_shortcut_hints(output: bool, confirm: bool) -> Vec<(&'static str, String)> {
    if confirm {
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
    }
}
