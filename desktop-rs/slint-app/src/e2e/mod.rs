//! The end-to-end driver (`--e2e-out DIR`): uses the window like a person
//! would, against a real Host, and saves a screenshot per stage. Each stage
//! waits (up to a limit) for what it expects, then acts.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model};

use crate::headless;

// ---- launch dialogs
mod launch_checks;
mod host_down_checks;
// ---- profile and overview
mod profile_checks;
// ---- the chat's scrolling
mod scroll_checks;
// ---- artifacts in the chat
mod artifact_checks;
// ---- artifacts from the keyboard alone
mod artifact_key_checks;
// ---- the error banner
mod banner_checks;
// ---- the chat's Send, Stop and jump-to-latest buttons
mod buttons_checks;
// ---- link hints
mod link_hint_checks;
mod theme_checks;
mod workspace_checks;
use workspace_checks::{composer_check, panes_check};
mod preference_checks;
use preference_checks::{switcher_check, settings_check, keymap_check, keymap_restart_check};
mod platform_checks;
use platform_checks::{voice_check, desktop_check, instance_check, diagnostics_check, preview_check, connection_check};
mod navigation_checks;
use navigation_checks::{lifecycle_check, narration_check, select_text_check, sidebar_check};
mod transcript_checks;
use transcript_checks::transcript_check;
mod feed_checks;
use feed_checks::{updates_check, teams_check};
mod visual_matrix;
mod studio_checks;
// ---- startup with a real Host's roster
mod startup_checks;
// ---- live items
mod live_checks;
mod observe_checks;
mod a2a_checks;
mod row_overlap_checks;
mod quiet_checks;
mod notify_checks;
mod conversation_checks;
// ---- the keyboard after the window loses and regains it
mod refocus_checks;
mod scrollbar_checks;
// ---- the reader's own font per theme
mod font_checks;
// ---- agent portraits at their device size
mod avatar_checks;
// ---- the in-app player (a synthetic clip, libmpv)
mod playback_checks;
// ---- message search and @-mentions
mod search_checks;
// ---- every preference (Ctrl+K, Settings, :set, the settings file)
mod customize_checks;
// ---- the chat's own zoom
mod zoom_checks;
mod codeblock_checks;
// ---- chats from all paired Hosts
mod all_hosts_checks;
// ---- vim mode: the keyboard without Ctrl
mod vim_checks;
// ---- a send as it is drawn: the grace period and the send animation
mod send_checks;
// ---- an agent's background processes by keyboard: list, output, stop
mod processes_checks;
// ---- what Stop did, who stopped it and why (Host contract 61)
mod stop_checks;
// ---- a stalled turn: the working indicator says so and offers Stop (#249)
mod stall_checks;
// ---- a failed turn explained: one card, repeats as one (contract 220)
mod turn_error_checks;
// ---- why an agent cannot answer now: one line in the row and the header (#918)
mod availability_checks;
// ---- the agent list kept, marked stale and retried when the snapshot fails
mod roster_checks;
mod explorer_checks;
// ---- a running helper under a finished one stays openable (#937)
mod nested_helper_checks;
// ---- a narrow window: the panes stay inside it
mod narrow_checks;
// ---- the Host's kept processes in the settings (lane_settings)
mod lanes_checks;
// ---- native forms (render_spec) in the chat
mod render_spec_checks;
// ---- Settings → Language switches the window's language at once
mod language_checks;
// ---- what animating costs the UI thread
mod budget_checks;

pub const PROMPT: &str = "Hello from the Slint desktop end-to-end run, please answer";

thread_local! {
    static FAILURES: Cell<i32> = const { Cell::new(0) };
    static STEP: Cell<usize> = const { Cell::new(0) };
    static STREAMED: Cell<bool> = const { Cell::new(false) };
    static SINCE: RefCell<Option<Instant>> = const { RefCell::new(None) };
    // The sidebar check's theme before its compact work shots.
    static THEME_BEFORE: RefCell<String> = const { RefCell::new(String::new()) };
    static WIDTH_BEFORE: Cell<f32> = const { Cell::new(0.0) };
    // Whether a row showed a Ctrl+J queue number when WIDTH_BEFORE was taken.
    static QUEUED_BEFORE: Cell<bool> = const { Cell::new(false) };
    // The sidebar check's turn timer as first read, to see it tick.
    static TURN_STAMP: RefCell<String> = const { RefCell::new(String::new()) };
    static TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

thread_local! {
    /// The send check's no-destination case: the next send reports a row
    /// no chat draws, so its copy has nowhere to go.
    static LOSE_SEND_ROW: Cell<bool> = const { Cell::new(false) };
}

/// Whether the next send's row is to be one no chat draws (once).
pub fn lose_send_row() -> bool {
    LOSE_SEND_ROW.with(|l| l.replace(false))
}

pub fn exit_code() -> i32 {
    FAILURES.with(|f| if f.get() == 0 { 0 } else { 1 })
}

fn check(ok: bool, what: &str) {
    println!("{} {what}", if ok { "ok  " } else { "FAIL" });
    if !ok {
        FAILURES.with(|f| f.set(f.get() + 1));
    }
}

/// Checks that the window asks for no size of its own (#846): Slint makes
/// the root's layout limits the window's minimum and maximum, and a limit
/// that changes (with the chat shown, a send) has the window system resize
/// the window, at its own scale rather than the reader's. None, and only
/// the user and the window system size it. The headless window is never
/// resized, so its size alone would prove nothing. Also that the window
/// still draws at the scale and logical size the check first saw.
pub(crate) fn check_window_size_free(window: &crate::AppWindow, when: &str) {
    use i_slint_core::item_tree::ItemTreeRc;
    use i_slint_core::layout::Orientation;
    let component = i_slint_core::window::WindowInner::from_pub(window.window()).component();
    let component = ItemTreeRc::borrow_pin(&component);
    let h = component.as_ref().layout_info(Orientation::Horizontal);
    let v = component.as_ref().layout_info(Orientation::Vertical);
    let free = h.min <= 0.0 && v.min <= 0.0 && h.max >= 1.0e6 && v.max >= 1.0e6;
    check(free, &format!("{when}: the window sets no minimum or maximum size of its own (width {}..{}, height {}..{})", h.min, h.max, v.min, v.max));
    // The window draws at the scale and logical size it had when the check
    // first looked: a chat switch, a send, a composer grown to several
    // lines or a '/' search never changes either (#852).
    let scale = window.window().scale_factor();
    let root = i_slint_core::window::WindowInner::from_pub(window.window())
        .window_item()
        .map(|item| (item.as_pin_ref().width().get(), item.as_pin_ref().height().get()))
        .unwrap_or_default();
    let now = (scale, root.0, root.1);
    let first = FIRST_LOOK.with(|first| {
        if first.get().is_none() {
            first.set(Some(now));
        }
        first.get().unwrap_or(now)
    });
    let same = (now.0 - first.0).abs() < 0.001 && (now.1 - first.1).abs() < 0.5 && (now.2 - first.2).abs() < 0.5;
    check(same, &format!("{when}: the window draws at scale {:.2} on {:.0}x{:.0} logical px, as it did ({:.2} on {:.0}x{:.0})", now.0, now.1, now.2, first.0, first.1, first.2));
}

thread_local! {
    /// The window's scale and its root's logical size when a check first
    /// looked (`check_window_size_free`).
    static FIRST_LOOK: std::cell::Cell<Option<(f32, f32, f32)>> = const { std::cell::Cell::new(None) };
}

fn finish() {
    row_overlap_checks::watch_verdict();
    println!("{}", if exit_code() == 0 { "E2E_PASS" } else { "E2E_FAIL" });
    if let Err(error) = slint::quit_event_loop() {
        eprintln!("clarp-slint: {error}");
    }
}

fn shot(out: &str, name: &str) {
    let path = format!("{out}/{name}.png");
    let saved = headless::save_frame(&path);
    check(saved.is_ok(), &format!("captured {name} {}", saved.err().unwrap_or_default()));
}

fn texts() -> Vec<String> {
    let Some(app) = crate::app() else { return Vec::new() };
    let engine = app.engine.borrow();
    engine
        .conversation(engine.selected_session())
        .map(|c| c.rows().iter().map(|m| if m.display_text.is_empty() { m.text.clone() } else { m.display_text.clone() }).collect())
        .unwrap_or_default()
}

pub fn start(out: String) {
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || step(&out));
    TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

fn advance() {
    STEP.with(|s| s.set(s.get() + 1));
    SINCE.with(|s| *s.borrow_mut() = Some(Instant::now()));
}

fn step(out: &str) {
    let Some(app) = crate::app() else { return };
    let since = SINCE.with(|s| *s.borrow_mut().get_or_insert_with(Instant::now));
    let current = STEP.with(Cell::get);
    if since.elapsed() > Duration::from_secs(30) {
        let engine = app.engine.borrow();
        check(false, &format!("timed out at step {current} (state {}, error {:?})", engine.connection_state(), engine.error()));
        drop(engine);
        finish();
        return;
    }
    // Watch every tick for the reply mid-stream.
    if current >= 3 && !STREAMED.with(Cell::get) {
        let texts = texts();
        if let Some(partial) = texts.iter().find(|t| t.contains("QA reply") && !t.contains(PROMPT)) {
            STREAMED.with(|s| s.set(true));
            // Draw the new rows before capturing them.
            slint::Timer::single_shot(Duration::from_millis(40), {
                let out = out.to_owned();
                let partial = partial.clone();
                move || {
                    println!("streaming frame shows: {partial}");
                    shot(&out, "04-streaming");
                }
            });
        }
    }
    let engine = app.engine.borrow();
    match current {
        0 => {
            if engine.connection_state() != "live" || engine.roster().agents().iter().filter(|a| !a.janitor).count() < 2 {
                return;
            }
            check(true, "live connection to the real Host");
            check(
                engine.roster().find("rachel").is_some() && engine.roster().find("mike").is_some(),
                "the roster lists the Host's agents",
            );
            drop(engine);
            app.engine.borrow_mut().select("rachel");
            crate::pump();
            advance();
        }
        1 => {
            let loaded = engine.selected_session() == "rachel" && engine.conversation("rachel").is_some_and(|c| !c.loading());
            if !loaded || since.elapsed() < Duration::from_millis(800) {
                return;
            }
            drop(engine);
            shot(out, "01-roster");
            headless::type_text(PROMPT);
            advance();
        }
        2 => {
            let draft = app.active_draft();
            if draft != PROMPT {
                return;
            }
            drop(engine);
            shot(out, "02-composed");
            headless::press(slint::platform::Key::Return);
            advance();
        }
        3 => {
            drop(engine);
            if !texts().iter().any(|t| t.contains(PROMPT)) {
                return;
            }
            let draft = app.active_draft();
            check(draft.is_empty(), "sending clears the composer");
            shot(out, "03-sent");
            advance();
        }
        4 => {
            drop(engine);
            if !texts().iter().any(|t| t.contains(&format!("QA reply: {PROMPT}"))) {
                return;
            }
            check(STREAMED.with(Cell::get), "the reply was seen streaming before it completed");
            advance();
        }
        5 => {
            if engine.sending() || since.elapsed() < Duration::from_millis(1200) {
                return;
            }
            // The QA Host refuses routes outside its turn lane (the model
            // catalog among them); that failure is the lane's, not the chat's.
            let refused_by_lane = engine.error_source() == "model-catalog";
            check(engine.error().is_empty() || refused_by_lane, &format!("no error: {:?} (from {:?})", engine.error(), engine.error_source()));
            drop(engine);
            shot(out, "05-replied");
            app.engine.borrow_mut().select("mike");
            crate::pump();
            advance();
        }
        _ => {
            let open = engine.selected_session() == "mike" && engine.conversation("mike").is_some_and(|c| !c.loading());
            if !open || since.elapsed() < Duration::from_millis(800) {
                return;
            }
            drop(engine);
            check(true, "the second chat opens");
            shot(out, "06-second-chat");
            TIMER.with(|t| t.borrow_mut().take());
            finish();
        }
    }
    let _ = app.window.upgrade().map(|w| w.window().request_redraw());
}

/// `--shot PATH --select SESSION [--theme ID]`: once live, open SESSION,
/// let it load and settle, save the window as PNG and quit.
/// `CLARP_SHOT_COMMAND` runs one command first ("settings", "help-keys",
/// "switcher"; `commands::run`'s names), to shoot the surface it opens.
pub fn start_shot(path: String, session: String) {
    let timer = slint::Timer::default();
    let started = Instant::now();
    let chosen = Cell::new(false);
    let command = Cell::new(std::env::var("CLARP_SHOT_COMMAND").ok().filter(|c| !c.is_empty()));
    let expected_page = std::env::var("CLARP_SHOT_COMMAND").unwrap_or_default();
    let settled: Cell<Option<Instant>> = Cell::new(None);
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(app) = crate::app() else { return };
        if started.elapsed() > Duration::from_secs(20) {
            check(false, "timed out waiting to capture");
            finish();
            return;
        }
        let live = app.engine.borrow().connection_state() == "live";
        if !live {
            return;
        }
        if !chosen.get() {
            chosen.set(true);
            app.engine.borrow_mut().select(&session);
            crate::pump();
            return;
        }
        let loaded = app.engine.borrow().conversation(&session).is_some_and(|c| !c.loading() && !c.rows().is_empty());
        if !loaded {
            return;
        }
        if let (Some(name), Some(window)) = (command.take(), crate::window()) {
            if name == "language-picker" {
                crate::commands::open_picker(&app, &window, "language");
            } else {
                check(crate::commands::run(&app, &window, &name), &format!("ran {name} before the shot"));
            }
            settled.set(Some(Instant::now()));
            return;
        }
        let since = *settled.get().get_or_insert_with(Instant::now);
        settled.set(Some(since));
        if since.elapsed() < Duration::from_millis(600) {
            return;
        }
        if let Some(window) = crate::window() {
            match expected_page.as_str() {
                "connection" => check(window.get_overlay() == "connection", "connection page visible at capture"),
                "language-picker" => check(window.get_switcher_open() && window.get_switcher_rows().row_count() >= 7, "language choices visible at capture"),
                _ => {}
            }
        }
        shot_to(&path);
        TIMER.with(|t| t.borrow_mut().take());
        finish();
    });
    TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

fn shot_to(path: &str) {
    let saved = headless::save_frame(path);
    check(saved.is_ok(), &format!("captured {path} {}", saved.err().unwrap_or_default()));
}

/// Posts a test control to the fake Host (`/__control/...`), which takes
/// no token. The check never runs against a real Host.
fn control(path: &str, body: &serde_json::Value) -> Result<(), String> {
    use std::io::{Read, Write};
    let base = std::env::var("CLARP_BASE_URL").map_err(|e| e.to_string())?;
    let url = url_host(&base).ok_or_else(|| format!("not a loopback Host: {base}"))?;
    let body = body.to_string();
    let mut stream = std::net::TcpStream::connect(&url).map_err(|e| e.to_string())?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {url}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).map_err(|e| e.to_string())?;
    if reply.starts_with("HTTP/1.1 200") { Ok(()) } else { Err(reply.lines().next().unwrap_or_default().to_owned()) }
}

/// "127.0.0.1:PORT" from a loopback base URL, else None.
fn url_host(base: &str) -> Option<String> {
    let rest = base.strip_prefix("http://127.0.0.1:")?;
    let port: u16 = rest.trim_end_matches('/').parse().ok()?;
    Some(format!("127.0.0.1:{port}"))
}

type Stage = (&'static str, Box<dyn FnMut(&crate::App, &crate::AppWindow, Duration) -> bool>);

/// Runs `stages` in order: each is polled every 100 ms until it returns
/// true, and fails the run if it takes over 15 s.
fn run_stages(mut stages: Vec<Stage>) {
    let timer = slint::Timer::default();
    let since = Cell::new(Instant::now());
    let index = Cell::new(0usize);
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
        let app = &*app;
        let Some((name, stage)) = stages.get_mut(index.get()) else {
            TIMER.with(|t| t.borrow_mut().take());
            finish();
            return;
        };
        let elapsed = since.get().elapsed();
        if elapsed > Duration::from_secs(15) {
            check(false, &format!("timed out: {name} (active pane {:?}, report {:?}, panes {:?})", app.active_id(), app.active_report(), app.pane_drafts()));
            TIMER.with(|t| t.borrow_mut().take());
            finish();
            return;
        }
        row_overlap_checks::watched(name);
        if stage(app, &window, elapsed) {
            index.set(index.get() + 1);
            since.set(Instant::now());
        }
        if !QUIET.with(Cell::get) {
            window.window().request_redraw();
        }
    });
    TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

thread_local! {
    /// The stages stop asking for frames: what is drawn is the app's own.
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// While a check counts the frames the app draws by itself.
fn quiet(on: bool) {
    QUIET.with(|q| q.set(on));
}

fn rows(_window: &crate::AppWindow) -> Vec<crate::MessageRow> {
    crate::app().and_then(|app| app.active_messages()).map(|m| m.iter().collect()).unwrap_or_default()
}

fn app_now() -> std::rc::Rc<crate::App> {
    crate::app().expect("the app runs")
}

fn report() -> crate::panes::Report {
    app_now().active_report()
}

fn view() -> crate::PaneView {
    app_now().active_view().unwrap_or_default()
}

fn width_before() -> f32 {
    WIDTH_BEFORE.with(Cell::get)
}

/// A drawn element's box in the window: (x, y, width, height).
type Rect = (f32, f32, f32, f32);

fn rect(e: &i_slint_backend_testing::ElementHandle) -> Rect {
    let (at, size) = (e.absolute_position(), e.size());
    (at.x, at.y, size.width, size.height)
}

/// The compact explorer's drawn work marks, in list order: (kind, count, box).
fn compact_marks() -> Vec<(String, String, Rect)> {
    use i_slint_backend_testing::ElementQuery;
    let Some(window) = crate::window() else { return Vec::new() };
    let mut marks: Vec<(String, String, Rect)> = ElementQuery::from_root(&window)
        .match_predicate(|e| e.accessible_id().is_some_and(|id| id.starts_with("compact-")))
        .find_all()
        .into_iter()
        .filter(|e| e.size().width > 0.0)
        .filter_map(|e| Some((e.accessible_id()?.to_string(), e.accessible_value()?.to_string(), rect(&e))))
        .collect();
    marks.sort_by(|a, b| a.2.1.total_cmp(&b.2.1).then(a.2.0.total_cmp(&b.2.0)));
    marks
}

/// The drawn process spinners, turning or still: their boxes.
fn spinners(turning: bool) -> Vec<Rect> {
    use i_slint_backend_testing::ElementQuery;
    let Some(window) = crate::window() else { return Vec::new() };
    let id = if turning { "ProcessSpinner::turning" } else { "ProcessSpinner::still" };
    ElementQuery::from_root(&window)
        .match_predicate(move |e| e.id().is_some_and(|a| a == id) && e.size().width > 0.0)
        .find_all()
        .into_iter()
        .map(|e| rect(&e))
        .collect()
}

fn within(inner: &Rect, outer: &Rect) -> bool {
    inner.0 >= outer.0 - 1.0 && inner.0 + inner.2 <= outer.0 + outer.2 + 1.0 && inner.1 >= outer.1 - 1.0 && inner.1 + inner.3 <= outer.1 + outer.3 + 1.0
}

/// The first drawn element whose accessible label is `label`: its box.
fn labelled(label: &str) -> Option<Rect> {
    use i_slint_backend_testing::ElementQuery;
    let (window, label) = (crate::window()?, label.to_owned());
    ElementQuery::from_root(&window)
        .match_predicate(move |e| e.size().width > 0.0 && e.accessible_label().is_some_and(|l| l == label.as_str()))
        .find_first()
        .map(|e| rect(&e))
}

/// The explorer row named `name`, as drawn.
fn explorer_row(name: &str) -> Option<Rect> {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};
    let (window, name) = (crate::window()?, name.to_owned());
    ElementQuery::from_root(&window)
        .match_predicate(move |e| e.accessible_role() == Some(AccessibleRole::ListItem) && e.accessible_label().is_some_and(|l| l == name.as_str()))
        .find_first()
        .map(|e| rect(&e))
}

/// `--check transcript --out DIR`: tool activity folds and opens (fetching
/// details the Host left out), a reader scrolling up stops following while
/// rows arrive, and End resumes it. Needs the fake Host.
pub fn start_check(name: &str, out: String) {
    // The other checks drive the classic keymap (J/K onto cards, Space for
    // the switcher, the composer after a split); the vim check drives vim
    // mode, which is on by default.
    if name != "vim" {
        if let Some(app) = crate::app() {
            // `row-overlap` exercises Keyboard focus chrome (`[i] Insert` folded
            // composer, `SETTINGS`, modal shortcut bar labels) alongside font
            // and interface scaling.
            if name == "row-overlap" {
                if let Some(window) = crate::window() {
                    crate::look::set_pref(&app, &window, "interactionmode", "keyboard");
                }
            }
            app.engine.borrow_mut().settings_mut().set(crate::vim_view::SETTING, false);
            // Browser-form and external-opener artifact checks exercise the
            // loopback form server / desktop opener rather than an embedded WebView.
            if matches!(
                name,
                "artifacts" | "artifact-open" | "artifact-summary" | "artifact-keys" | "form-events" | "form-log"
            ) {
                app.engine.borrow_mut().settings_mut().set(clarp_core::prefs::IN_PANEL_WEBVIEW_KEY, "off");
            }
        }
    }
    match name {
        "transcript" => {
            row_overlap_checks::watch();
            transcript_check(out)
        }
        "scroll" => {
            row_overlap_checks::watch();
            scroll_checks::scroll_check(out)
        }
        "scroll-jump" => scroll_checks::scroll_jump_check(out),
        "scroll-paint" => scroll_checks::scroll_paint_check(out),
        "scroll-flash" => scroll_checks::scroll_flash_check(out),
        "scroll-shake" => scroll_checks::scroll_shake_check(out),
        "scrollbar" => {
            row_overlap_checks::watch();
            scrollbar_checks::scrollbar_check(out)
        }
        "startup" => startup_checks::startup_check(out),
        "composer" => composer_check(out),
        "panes" => panes_check(out),
        "switcher" => switcher_check(out),
        "settings" => settings_check(out),
        "language" => language_checks::language_check(out),
        "keymap" => keymap_check(out),
        "voice" => voice_check(out),
        "desktop" => desktop_check(out),
        "notify-restart" => notify_checks::restart_check(),
        "notify-daemon" => notify_checks::notify_daemon_check(out),
        "instance" => instance_check(out),
        "diagnostics" => diagnostics_check(out),
        "preview" => preview_check(out),
        "connection" => connection_check(out),
        "lifecycle" => lifecycle_check(out),
        "narration" => narration_check(out),
        "select-text" => select_text_check(out),
        "sidebar" => sidebar_check(out),
        "nested-helper" => nested_helper_checks::nested_helper_check(out),
        "nested-helper-host" => nested_helper_checks::nested_helper_host_check(out),
        // ---- updates and teams
        "updates" => updates_check(out),
        "teams" => teams_check(out),
        // ---- launch dialogs
        "launch" => launch_checks::launch_check(out),
        "agent-dialogs" => launch_checks::agent_dialogs_check(out),
        // ---- profile and agent overlays
        "profile" => profile_checks::profile_check(out),
        "extras" => profile_checks::extras_check(out),
        "backend-row" => profile_checks::backend_row_check(out),
        "profile-keys" => profile_checks::profile_keys_check(out),
        "artifacts" => {
            row_overlap_checks::watch();
            artifact_checks::artifacts_check(out)
        }
        "receipts" => {
            row_overlap_checks::watch();
            artifact_checks::receipts_check(out)
        }
        "form-events" => artifact_checks::form_events_check(out),
        "render-spec" => render_spec_checks::render_spec_check(out),
        "form-log" => artifact_checks::form_log_check(out),
        "artifact-open" => artifact_checks::artifact_open_check(out),
        "artifact-summary" => artifact_checks::artifact_summary_check(out),
        "artifact-keys" => artifact_key_checks::artifact_keys_check(out),
        "banner" => banner_checks::banner_check(out),
        "composer-buttons" => buttons_checks::buttons_check(out),
        "refocus" => refocus_checks::refocus_check(out),
        "vim" => vim_checks::vim_check(out),
        "layout-warning" => banner_checks::layout_warning_check(out),
        "themes" => theme_checks::themes_check(out),
        "visual-matrix" => visual_matrix::start(out),
        "theme-studio" => studio_checks::start(out),
        "narrow" => narrow_checks::narrow_check(out),
        "codeblocks" => codeblock_checks::codeblocks_check(out),
        "fonts" => font_checks::fonts_check(out),
        "avatars" => avatar_checks::avatars_check(out),
        "host-down" => host_down_checks::host_down_check(out),
        "playback" => playback_checks::playback_check(out, false),
        "playback-audio" => playback_checks::playback_check(out, true),
        "link-hints" => link_hint_checks::link_hints_check(out),
        "live" => {
            row_overlap_checks::watch();
            live_checks::live_check(out)
        }
        "quiet-chat" => quiet_checks::quiet_chat_check(out),
        "agent-messages" => quiet_checks::agent_messages_check(out),
        "conversation-view" => conversation_checks::conversation_view_check(out),
        "audience-flip" => conversation_checks::audience_flip_check(out),
        "observe" => observe_checks::observe_check(out),
        "message-search" => search_checks::message_search_check(out),
        "host-search" => search_checks::host_search_check(out),
        "find-in-chat" => search_checks::find_in_chat_check(out),
        "mention" => search_checks::mention_check(out),
        "processes" => processes_checks::processes_check(out),
        "stop-receipt" => stop_checks::stop_receipt_check(out),
        "stalled-turn" => stall_checks::stalled_turn_check(out),
        "turn-errors" => turn_error_checks::turn_errors_check(out),
        "agent-availability" => availability_checks::agent_availability_check(out),
        "kept-processes" => lanes_checks::kept_processes_check(out),
        "all-hosts" => all_hosts_checks::all_hosts_check(out),
        "roster-stale" => roster_checks::roster_stale_check(out),
        "roster-rows" => roster_checks::roster_rows_check(out),
        "explorer" => explorer_checks::explorer_check(out),
        "frame-budget" => budget_checks::frame_budget_check(out),
        "a2a" => {
            row_overlap_checks::watch();
            a2a_checks::a2a_check(out)
        }
        "row-overlap" => {
            row_overlap_checks::watch();
            row_overlap_checks::row_overlap_check(out)
        }
        "customize" => {
            row_overlap_checks::watch();
            customize_checks::customize_check(out)
        }
        "chat-zoom" => {
            row_overlap_checks::watch();
            zoom_checks::zoom_check(out)
        }
        "send" => {
            row_overlap_checks::watch();
            send_checks::send_check(out)
        }
        _ => {
            check(false, &format!("no check named {name}"));
            finish();
        }
    }
}

/// The fake Host's request log (`CLARP_TEST_HOST_LOG`): its `/send`s.
fn sends() -> Vec<serde_json::Value> {
    posts("/send")
}

fn posts(path: &str) -> Vec<serde_json::Value> {
    let Some(log) = std::env::var_os("CLARP_TEST_HOST_LOG") else { return Vec::new() };
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry["method"] == "POST" && entry["path"] == path)
        .collect()
}

/// Runs a command as its key or the switcher would.
fn run_command(window: &crate::AppWindow, action: &str) {
    if let Some(app) = crate::app() {
        crate::commands::run(&app, window, action);
    }
}

/// Whether an element with accessible id `id` is drawn with a size.
fn spoken_drawn(id: &str) -> bool {
    use i_slint_backend_testing::ElementQuery;
    let Some(window) = crate::window() else { return false };
    let id = id.to_owned();
    ElementQuery::from_root(&window)
        .match_predicate(move |e| e.accessible_id().is_some_and(|a| a == id.as_str()) && e.size().width > 0.0 && e.size().height > 0.0)
        .find_first()
        .is_some()
}

// ---- updates and teams

/// The fake Host's requests for `method` and `path`.
fn requests(method: &str, path: &str) -> Vec<serde_json::Value> {
    let Some(log) = std::env::var_os("CLARP_TEST_HOST_LOG") else { return Vec::new() };
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry["method"] == method && entry["path"] == path)
        .collect()
}

/// A left click at (x, y) in the window, as a mouse sends it.
fn click_at(window: &crate::AppWindow, x: f32, y: f32) {
    use slint::platform::{PointerEventButton, WindowEvent};
    let position = slint::LogicalPosition::new(x, y);
    let window = window.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
    window.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
    window.dispatch_event(WindowEvent::PointerExited);
}
