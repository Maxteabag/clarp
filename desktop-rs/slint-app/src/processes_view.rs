//! An agent's background work: thin Slint bridge bindings over
//! [`clarp_presenter::processes`].

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::json::{self, Object};
use clarp_core::tr;
use clarp_presenter::processes::{
    self as presenter, OUTPUT_LINES, ProcessHelperVm, ProcessJobVm, ProcessRow as Row,
    ProcessTarget as Target, is_active_job, is_stoppable_job, job_title, listed_job,
};
use serde_json::Value;
use slint::{ComponentHandle, Model, SharedString};

#[allow(unused_imports)]
pub(crate) use clarp_presenter::processes::status_word;

use crate::{App, AppWindow, ProcessHelper, ProcessJob, commands};

// i18n-screen: processes

pub const OVERLAY: &str = "processes";

const OUTPUT_EVERY: u32 = 2;

#[derive(Debug, Default)]
struct Panel {
    session: String,
    rows: Vec<Row>,
    cursor: usize,
    output: String,
    direct: bool,
    back: usize,
    confirm: Option<Target>,
    note: String,
    stopped: Option<(String, String)>,
    origin: &'static str,
    ticks: u32,
}

thread_local! {
    static PANEL: RefCell<Panel> = RefCell::new(Panel::default());
    static TICK: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn text(object: &Object, key: &str) -> String {
    json::js_string(object.get(key))
}

fn to_slint_job(j: ProcessJobVm) -> ProcessJob {
    ProcessJob {
        title: j.title.into(),
        detail: j.detail.into(),
        elapsed: j.elapsed.into(),
        heartbeat: j.heartbeat.into(),
        sub_agent: j.sub_agent,
        can_stop: j.can_stop,
        outcome: j.outcome.into(),
        id: j.id.into(),
    }
}

fn to_slint_helper(h: ProcessHelperVm) -> ProcessHelper {
    ProcessHelper {
        session: h.session.into(),
        name: h.name.into(),
        detail: h.detail.into(),
    }
}

pub fn is_open(app: &App) -> bool {
    *app.overlay.borrow() == OVERLAY
}

pub fn open_at(app: &App, window: &AppWindow, session: &str, x: f32, y: f32) {
    let bridge = window.global::<crate::ProcessesBridge>();
    bridge.set_centered(false);
    bridge.set_anchor_x(x);
    bridge.set_anchor_y(y);
    open(app, window, session, "");
    PANEL.with(|p| p.borrow_mut().origin = "composer");
}

pub fn toggle(app: &App, window: &AppWindow) {
    if is_open(app) {
        commands::close_overlay(app, window);
        return;
    }
    window.global::<crate::ProcessesBridge>().set_centered(true);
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
        *p.borrow_mut() = Panel {
            session: session.to_owned(),
            output: job.to_owned(),
            direct: !job.is_empty(),
            origin,
            ..Panel::default()
        };
    });
    commands::open_overlay(app, window, OVERLAY);
    app.engine.borrow_mut().load_background_jobs();
    if !job.is_empty() {
        app.engine.borrow_mut().load_job_detail(job);
    }
    show(app, window);
    window.invoke_focus_processes();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
            return;
        };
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

pub fn set_origin(composer: bool) {
    PANEL.with(|p| p.borrow_mut().origin = if composer { "composer" } else { "pane" });
}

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

pub fn show(app: &App, window: &AppWindow) {
    if !is_open(app) {
        return;
    }
    let engine = app.engine.borrow();
    let now = chrono::Utc::now().timestamp_millis();
    let (session, output) = PANEL.with(|p| (p.borrow().session.clone(), p.borrow().output.clone()));
    let list_vm = presenter::project_processes_list(&*engine, &session, now);
    let jobs: Vec<ProcessJob> = list_vm.jobs.into_iter().map(to_slint_job).collect();
    let helpers: Vec<ProcessHelper> = list_vm.helpers.into_iter().map(to_slint_helper).collect();
    let rows = list_vm.rows;
    let (cursor, confirm, note, back) = PANEL.with(|p| {
        let p = &mut *p.borrow_mut();
        let current = p.rows.get(p.cursor).cloned();
        p.cursor = current
            .and_then(|c| rows.iter().position(|r| *r == c))
            .unwrap_or(p.cursor)
            .min(rows.len().saturating_sub(1));
        p.rows = rows.clone();
        let note = match &p.stopped {
            Some((stopped, name)) => {
                let said = engine.stop_notice(stopped);
                if said.is_empty() {
                    p.note.clone()
                } else {
                    format!("{name}: {said}")
                }
            }
            None => p.note.clone(),
        };
        (p.cursor, p.confirm.clone(), note, p.back)
    });
    let bridge = window.global::<crate::ProcessesBridge>();
    bridge.set_name(list_vm.name.into());
    bridge.set_count(list_vm.count.into());
    crate::model_sync::sync_model_rc(&bridge.get_jobs(), jobs, |m| bridge.set_jobs(m));
    crate::model_sync::sync_model_rc(&bridge.get_helpers(), helpers, |m| bridge.set_helpers(m));
    bridge.set_note((if note.is_empty() { list_vm.empty } else { note }).into());
    bridge.set_cursor(cursor as i32);
    bridge.set_mode(if output.is_empty() {
        "list".into()
    } else {
        "output".into()
    });
    bridge.set_confirm(presenter::confirm_stop_message(confirm.as_ref()).into());
    if !output.is_empty() {
        let out_vm = presenter::project_process_output(&*engine, &output, back, now);
        PANEL.with(|p| p.borrow_mut().back = out_vm.back);
        bridge.set_output_title(out_vm.title.into());
        bridge.set_output_status(out_vm.status.into());
        bridge.set_output_progress(out_vm.progress.into());
        crate::model_sync::sync_model_rc(
            &bridge.get_output_lines(),
            out_vm.lines.into_iter().map(SharedString::from).collect(),
            |m| bridge.set_output_lines(m),
        );
        bridge.set_output_back(out_vm.back as i32);
        crate::model_sync::sync_model_rc(
            &bridge.get_output_events(),
            out_vm.events.into_iter().map(SharedString::from).collect(),
            |m| bridge.set_output_events(m),
        );
        bridge.set_output_note(out_vm.note.into());
        bridge.set_output_outcome(out_vm.outcome.into());
        bridge.set_output_stoppable(out_vm.stoppable);
        bridge.set_output_owner(out_vm.owner.into());
    }
    drop(engine);
    let (is_output, direct, has_confirm) = PANEL.with(|p| {
        let p = p.borrow();
        (!p.output.is_empty(), p.direct, p.confirm.is_some())
    });
    let row_count = bridge.get_jobs().row_count() + bridge.get_helpers().row_count();
    bridge.set_hint(
        presenter::processes_hint_line(
            has_confirm,
            is_output,
            direct,
            bridge.get_output_stoppable(),
            row_count,
        )
        .into(),
    );
}

pub fn hints() -> Vec<crate::Hint> {
    let (output, confirm) = PANEL.with(|p| (!p.borrow().output.is_empty(), p.borrow().confirm.is_some()));
    presenter::processes_shortcut_hints(output, confirm)
        .into_iter()
        .map(|(keys, label)| crate::Hint {
            keys: keys.into(),
            label: label.into(),
        })
        .collect()
}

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
            "PageUp" => scroll(OUTPUT_LINES as i64),
            "PageDown" => scroll(-(OUTPUT_LINES as i64)),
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
        p.back = (p.back as i64).saturating_add(by).max(0) as usize;
    });
    true
}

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

fn activate(app: &Rc<App>, window: &AppWindow) {
    let row = PANEL.with(|p| p.borrow().rows.get(p.borrow().cursor).cloned());
    match row {
        Some(Row::Job(id)) => open_output(app, window, &id),
        Some(Row::Helper(session)) => open_helper(app, window, &session),
        None => {}
    }
}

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

pub fn open_helper(app: &Rc<App>, window: &AppWindow, session: &str) {
    commands::close_overlay(app, window);
    crate::updates_view::open_chat(app, window, session);
}

fn open_owner(app: &Rc<App>, window: &AppWindow) {
    let output = PANEL.with(|p| p.borrow().output.clone());
    let session = listed_job(&*app.engine.borrow(), &output)
        .map(|j| text(&j, "session"))
        .unwrap_or_default();
    if session.is_empty() || app.engine.borrow().roster().find(&session).is_none() {
        return;
    }
    commands::close_overlay(app, window);
    crate::updates_view::open_chat(app, window, &session);
}

fn ask_stop(app: &App, window: &AppWindow) {
    let (output, row) = PANEL.with(|p| {
        let p = p.borrow();
        (p.output.clone(), p.rows.get(p.cursor).cloned())
    });
    let row = if output.is_empty() {
        row
    } else {
        Some(Row::Job(output))
    };
    let target = {
        let engine = app.engine.borrow();
        match row {
            Some(Row::Job(id)) => listed_job(&*engine, &id)
                .filter(is_stoppable_job)
                .map(|job| {
                    let generation = json::integer(&job, "generation");
                    Target::Job {
                        title: job_title(&job),
                        generation: (generation > 0).then_some(generation),
                        id,
                    }
                }),
            Some(Row::Helper(session)) => Some(Target::Helper {
                name: engine.chat_name(&session),
                session,
            }),
            None => None,
        }
    };
    PANEL.with(|p| p.borrow_mut().confirm = target);
    show(app, window);
}

pub fn ask_stop_row(app: &App, window: &AppWindow, kind: &str, id: &str) {
    let row = if kind == "helper" {
        Row::Helper(id.to_owned())
    } else {
        Row::Job(id.to_owned())
    };
    PANEL.with(|p| {
        let p = &mut *p.borrow_mut();
        if let Some(at) = p.rows.iter().position(|r| *r == row) {
            p.cursor = at;
        }
    });
    ask_stop(app, window);
}

pub fn answer(app: &App, window: &AppWindow, stop: bool) {
    if stop {
        confirm_stop(app, window);
    } else {
        PANEL.with(|p| p.borrow_mut().confirm = None);
    }
    show(app, window);
}

fn confirm_stop(app: &App, _window: &AppWindow) {
    let Some(target) = PANEL.with(|p| p.borrow_mut().confirm.take()) else {
        return;
    };
    match target {
        Target::Job { id, generation, .. } => {
            app.engine
                .borrow_mut()
                .cancel_background_job_run(&id, generation);
        }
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
            .map(|j| to_slint_job(presenter::project_job_row(engine, j, now, true)))
            .collect();
        let running = engine
            .background_jobs()
            .iter()
            .filter_map(Value::as_object)
            .filter(|j| is_active_job(&text(j, "status")))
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
            let mut view = to_slint_job(presenter::project_job_row(engine, &job, now, false));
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
        jobs = engine
            .background_jobs()
            .iter()
            .filter_map(Value::as_object)
            .filter(|j| text(j, "session") == session)
            .map(|j| to_slint_job(presenter::project_job_row(engine, j, now, false)))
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
                    // i18n: Running processes, label for a supporting agent without an extra status
                    tr!("helper").into()
                } else {
                    // i18n: Running processes, short supporting agent label followed by its current status
                    format!("{} · {status}", tr!("helper")).into()
                },
            }
        })
        .collect();
    let reported_total = json::integer(&processes, "total").max(0) as usize;
    let total = reported_total.max(jobs.len() + helpers.len());
    (jobs, helpers, total)
}

pub fn stop_direct(app: &App, kind: &str, id: &str) {
    if id.is_empty() {
        return;
    }
    if kind == "helper" {
        app.engine.borrow_mut().stop_session(id);
    } else {
        let generation = {
            let engine = app.engine.borrow();
            listed_job(&*engine, id)
                .map(|j| json::integer(&j, "generation"))
                .filter(|g| *g > 0)
        };
        app.engine
            .borrow_mut()
            .cancel_background_job_run(id, generation);
    }
}
