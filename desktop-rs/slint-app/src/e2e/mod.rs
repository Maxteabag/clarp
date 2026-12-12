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
mod protocol_checks;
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
// ---- startup with a real Host's roster
mod startup_checks;
// ---- live items
mod live_checks;
mod observe_checks;
mod a2a_checks;
mod row_overlap_checks;
mod quiet_checks;
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
        "notify-restart" => notify_checks::restart_check(),
        #[cfg(target_os = "linux")]
        "notify-daemon" => notify_checks::notify_daemon_check(out),
        "instance" => instance_check(out),
        "protocol-links" => protocol_checks::run(),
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
        #[cfg(target_os = "linux")]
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

/// `--check composer --out DIR`: drafts belong to their chat, a file is
/// attached (Ctrl+Shift+O, `CLARP_TEST_ATTACH_FILE`), uploaded and removed,
/// the queue and quota notices show, Ctrl+Enter queues the text with the
/// attachment's path, and Escape hands the keyboard to the transcript.
fn composer_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    let stages: Vec<Stage> = vec![
        ("rachel open", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.loading() && !c.rows().is_empty());
            if !open {
                return false;
            }
            app_now().focus_composer();
            headless::type_text("draft one");
            true
        })),
        ("typed", Box::new(|app, window, _| {
            if app_now().active_draft() != "draft one" {
                return false;
            }
            check(report().composer_focused, "the composer has the keyboard");
            check(app.engine.borrow().draft("rachel") == "draft one", "typing keeps the chat's draft");
            window.invoke_chat_chosen("mike".into());
            true
        })),
        ("other chat", Box::new(|app, window, _| {
            if app.engine.borrow().selected_session() != "mike" {
                return false;
            }
            check(app_now().active_draft().is_empty(), "another chat has its own (empty) draft");
            window.invoke_chat_chosen("rachel".into());
            true
        })),
        ("back", Box::new(|_, _window, _| {
            if app_now().active_draft() != "draft one" {
                return false;
            }
            check(true, "returning restores the chat's draft");
            app_now().focus_composer();
            headless::press_with(&[Key::Control, Key::Shift], "O");
            true
        })),
        ("uploading", Box::new(|_, _window, _| {
            if view().attachments.row_count() == 0 {
                return false;
            }
            let chip = view().attachments.row_data(0).expect("chip");
            check(chip.name == "photo.png", &format!("Ctrl+Shift+O attaches the file: {} ({})", chip.name, chip.status));
            check(chip.thumbnail.size().width > 0, "an image shows its thumbnail");
            true
        })),
        ("uploaded", Box::new(|_, window, _| {
            let ready = view().attachments.row_data(0).is_some_and(|c| c.status == "ready");
            if !ready || !view().can_send {
                return false;
            }
            check(true, "the upload finishes and the message can be sent");
            let id = view().attachments.row_data(0).expect("chip").id;
            window.invoke_remove_attachment(app_now().active_id(), id);
            true
        })),
        ("removed", Box::new(|_, window, _| {
            if view().attachments.row_count() != 0 {
                return false;
            }
            check(true, "a chip's remove button drops the attachment");
            window.invoke_attach(app_now().active_id());
            let quota = serde_json::json!({"session": "rachel", "set": {"queued_turn_count": 2,
                "backend_quota": {"state": "exhausted", "provider_id": "claude", "reason": "rate_limited"}}});
            check(control("/__control/agent", &quota).is_ok(), "the Host reports a queue and an exhausted quota");
            true
        })),
        ("notices", Box::new(move |_, _window, elapsed| {
            let ready = view().attachments.row_data(0).is_some_and(|c| c.status == "ready");
            if !ready || view().queued != 2 || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(view().quota_notice.starts_with("Claude is out of quota"), &format!("the quota notice shows: {:?}", view().quota_notice));
            shot(&out2, "composer-01-notices");
            app_now().focus_composer();
            headless::press_with(&[Key::Control], Key::Return);
            true
        })),
        ("queued", Box::new(|app, _window, _| {
            let Some(send) = sends().pop() else { return false };
            check(
                send["body"]["text"] == "draft one /srv/uploads/photo.png" && send["body"]["queue_if_busy"] == true,
                &format!("Ctrl+Enter queues the text with the attachment's path: {}", send["body"]),
            );
            check(app_now().active_draft().is_empty() && view().attachments.row_count() == 0, "sending clears the draft and the chips");
            check(app.engine.borrow().draft("rachel").is_empty(), "and the saved draft");
            true
        })),
        ("working", Box::new(|app, _window, _| {
            let state = app.engine.borrow().roster().find("rachel").map(|a| a.latest_state.clone()).unwrap_or_default();
            if state != "thinking" {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("left", Box::new(|_, _window, elapsed| {
            if !report().transcript_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(posts("/stop").is_empty(), "Escape in the composer only leaves it, even while the agent works");
            headless::press(Key::Escape);
            true
        })),
        ("escape-never-stops", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(200) {
                return false;
            }
            check(
                posts("/stop").is_empty() && report().transcript_focused,
                "Escape in the conversation never stops a working agent",
            );
            headless::press_with(&[Key::Control], ".");
            true
        })),
        ("stopped", Box::new(|_, _window, _| {
            if posts("/stop").is_empty() {
                return false;
            }
            check(report().transcript_focused, "explicit Ctrl+. stops the working agent");
            // Back to the composer for the idle Escape below.
            headless::press("i");
            let now = chrono::Utc::now().timestamp_millis();
            let idle = serde_json::json!({"type": "agent-state", "session": "rachel", "kind": "idle", "ts": now});
            check(control("/__control/event", &idle).is_ok(), "the agent goes idle");
            true
        })),
        ("idle", Box::new(|app, _window, _| {
            let state = app.engine.borrow().roster().find("rachel").map(|a| a.latest_state.clone()).unwrap_or_default();
            if state != "idle" {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("escape", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(200) {
                return false;
            }
            check(report().transcript_focused && !report().composer_focused, "Escape hands the keyboard to the transcript");
            // The "clipboard" holds an image: Ctrl+V in the composer attaches it.
            let clipboard = std::env::var_os("CLARP_TEST_CLIPBOARD").expect("check.sh sets the clipboard file");
            let image = std::fs::read(std::env::var_os("CLARP_TEST_ATTACH_FILE").expect("check.sh sets the photo")).expect("the photo");
            std::fs::write(clipboard, image).expect("the clipboard file");
            app_now().focus_composer();
            true
        })),
        ("paste", Box::new(|_, _window, _| {
            if !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control], "v");
            true
        })),
        ("pasted", Box::new(|_, _window, _| {
            let chip = view().attachments.row_data(0);
            let Some(chip) = chip.filter(|c| c.status == "ready") else { return false };
            check(chip.name.ends_with(".png") && app_now().active_draft().is_empty(), &format!("Ctrl+V with an image copied attaches it without typing: {}", chip.name));
            headless::press_with(&[Key::Control], "e");
            true
        })),
        ("explorer", Box::new(|_, window, _| {
            if !window.get_sidebar_focused() {
                return false;
            }
            check(true, "Ctrl+E goes from the composer straight to the explorer");
            headless::press_with(&[Key::Control], "h");
            true
        })),
        ("chat", Box::new(|_, window, _| {
            if !report().transcript_focused {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT", "and Ctrl+H to the chat");
            headless::press_with(&[Key::Control], "r");
            true
        })),
        ("recent", Box::new(|_, window, _| {
            if !window.get_switcher_open() || window.get_switcher_rows().row_count() == 0 {
                return false;
            }
            let first = window.get_switcher_rows().row_data(0).map(|r| r.label.to_string()).unwrap_or_default();
            check(first == "Mike", &format!("Ctrl+R lists the recent agents, the one before this chat first: {first}"));
            headless::press(Key::Return);
            true
        })),
        ("back", Box::new(|app, _window, _| {
            if app.engine.borrow().selected_session() != "mike" {
                return false;
            }
            check(true, "and Enter goes back to it");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check panes --out DIR`: splitting, a draft shared by panes on one
/// chat, moving between panes, the sidebar's J/K/Enter, zoom, close, and
/// the shortcut bar following the keyboard. Keys go through the keyboard
/// map exactly as typed.
fn panes_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    fn drafts() -> Vec<(String, String, String)> {
        app_now().pane_drafts()
    }
    let stages: Vec<Stage> = vec![
        ("rachel open", Box::new(|app, window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.loading() && !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            check(window.get_keyboard_mode() == "INSERT", &format!("the shortcut bar says INSERT in the composer: {}", window.get_keyboard_mode()));
            headless::press_with(&[Key::Control, Key::Alt], "v");
            true
        })),
        ("split", Box::new(move |app, _window, _| {
            if app.engine.borrow().panes().pane_count() != 2 || !report().composer_focused {
                return false;
            }
            let panes = drafts();
            check(panes.iter().all(|(_, session, _)| session == "rachel"), "Ctrl+Alt+V splits the chat into a second pane");
            check(app.engine.borrow().panes().active_pane_id() == panes[1].0, &format!("the new pane is active, its composer focused: {} of {panes:?}", app.engine.borrow().panes().active_pane_id()));
            headless::type_text("shared");
            true
        })),
        ("shared draft", Box::new(|_, window, _| {
            let panes = drafts();
            if panes.iter().any(|(_, _, draft)| draft != "shared") {
                return false;
            }
            check(true, "typing in one pane shows the draft in the other pane on that chat");
            window.invoke_chat_chosen("mike".into());
            true
        })),
        ("two chats", Box::new(move |app, _window, elapsed| {
            let panes = drafts();
            let loaded = app.engine.borrow().conversation("mike").is_some_and(|c| !c.rows().is_empty());
            if panes.get(1).is_none_or(|p| p.1 != "mike") || !loaded || elapsed < Duration::from_millis(600) {
                return false;
            }
            check(panes[0].1 == "rachel", "choosing a chat opens it in the active pane only");
            check(panes[1].2.is_empty(), "the other chat has its own draft");
            shot(&out2, "panes-01-split");
            headless::press_with(&[Key::Control, Key::Alt], Key::LeftArrow);
            true
        })),
        ("moved left", Box::new(|app, _window, _| {
            if app.engine.borrow().selected_session() != "rachel" {
                return false;
            }
            check(app.engine.borrow().panes().active_pane_id() == drafts()[0].0, "Ctrl+Alt+Left moves to the left pane and selects its chat");
            headless::press(Key::Escape);
            true
        })),
        ("navigating", Box::new(|_, window, _| {
            if !report().transcript_focused {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT", &format!("Escape leaves the composer for the conversation: {}", window.get_keyboard_mode()));
            headless::press("e");
            true
        })),
        ("sidebar", Box::new(|_, window, _| {
            if !window.get_sidebar_focused() {
                return false;
            }
            check(window.get_keyboard_mode() == "EXPLORER" && window.get_sidebar_cursor() == "rachel", "E moves to the explorer, on the open chat");
            headless::press("j");
            true
        })),
        ("cursor", Box::new(|_, window, _| {
            if window.get_sidebar_cursor() == "rachel" {
                return false;
            }
            check(window.get_sidebar_cursor() == "mike", &format!("J moves the cursor down: {}", window.get_sidebar_cursor()));
            headless::press(Key::Return);
            true
        })),
        ("opened", Box::new(|app, _window, _| {
            if app.engine.borrow().selected_session() != "mike" || !report().composer_focused {
                return false;
            }
            check(drafts()[0].1 == "mike", "Enter opens the chat in the active pane, ready to type");
            headless::press_with(&[Key::Control, Key::Alt], "z");
            true
        })),
        ("zoomed", Box::new(|app, _window, _| {
            if app.engine.borrow().panes().zoomed_pane_id().is_empty() {
                return false;
            }
            let shown = view();
            check(shown.shown && shown.width == 1.0, "Ctrl+Alt+Z zooms the active pane to the whole workspace");
            headless::press_with(&[Key::Control, Key::Alt], "z");
            true
        })),
        ("unzoomed", Box::new(|app, _window, _| {
            if !app.engine.borrow().panes().zoomed_pane_id().is_empty() {
                return false;
            }
            headless::press_with(&[Key::Control, Key::Alt], "x");
            true
        })),
        ("closed", Box::new(|app, window, _| {
            if app.engine.borrow().panes().pane_count() != 1 {
                return false;
            }
            check(true, "Ctrl+Alt+X closes the active pane");
            check(!window.get_shortcuts_visible(), "the shortcut bar is hidden by default in Standard mode");
            headless::press_with(&[Key::Control, Key::Shift], "K");
            true
        })),
        ("bar toggled", Box::new(|_, window, _| {
            if !window.get_shortcuts_visible() {
                return false;
            }
            check(true, "Ctrl+Shift+K shows the shortcut bar");
            headless::press_with(&[Key::Control, Key::Shift], "K");
            true
        })),
        ("bar hidden", Box::new(|_, window, _| {
            if window.get_shortcuts_visible() {
                return false;
            }
            check(true, "Ctrl+Shift+K hides the shortcut bar again");
            headless::press_with(&[Key::Control, Key::Alt], "s");
            true
        })),
        ("split down", Box::new(|app, window, _| {
            if app.engine.borrow().panes().pane_count() != 2 || window.get_splits().row_count() != 1 {
                return false;
            }
            let split = window.get_splits().row_data(0).expect("split");
            check(!split.vertical && (split.ratio - 0.5).abs() < 0.01, "Ctrl+Alt+S splits down, half and half");
            window.invoke_resize_split(split.id, 0.3);
            true
        })),
        ("resized", Box::new(|_, window, _| {
            let ratio = window.get_splits().row_data(0).map(|s| s.ratio).unwrap_or(0.0);
            if (ratio - 0.3).abs() > 0.01 {
                return false;
            }
            check((view().height - 0.7).abs() < 0.01 || (view().height - 0.3).abs() < 0.01, "dragging the split resizes the panes");
            check(window.get_workspace_bar(), "the workspace bar shows by default, as in the Qt app");
            window.invoke_create_workspace();
            true
        })),
        ("second workspace", Box::new(|app, window, _| {
            if window.get_workspaces().row_count() != 2 {
                return false;
            }
            let active = window.get_workspaces().iter().find(|w| w.active).map(|w| w.name.to_string()).unwrap_or_default();
            check(active == "Workspace 2", &format!("a new workspace gets a tab and opens: {active}"));
            check(app.engine.borrow().panes().pane_count() == 1, "with a single pane");
            headless::press_with(&[Key::Control, Key::Alt], "w");
            true
        })),
        ("back", Box::new(|app, window, _| {
            let active = window.get_workspaces().iter().find(|w| w.active).map(|w| w.name.to_string()).unwrap_or_default();
            if active != "Main" {
                return false;
            }
            check(app.engine.borrow().panes().pane_count() == 2, "Ctrl+Alt+W returns to the first workspace and its two panes");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check switcher --out DIR`: Ctrl+K opens it from the composer, typing
/// ranks agents first, Up/Down/Enter choose, commands and settings run, and
/// Escape closes it with the composer's keyboard back.
fn switcher_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    let out3 = out.clone();
    let out4 = out.clone();
    let theme_before = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let theme_before2 = theme_before.clone();
    fn first(window: &crate::AppWindow) -> String {
        window.get_switcher_rows().row_data(0).map(|r| format!("{}:{}", r.kind, r.label)).unwrap_or_default()
    }
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("open", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_keyboard_mode() == "MODAL", "Ctrl+K opens the switcher over everything");
            check(first(window).starts_with("command:"), &format!("with no query, commands come first: {}", first(window)));
            headless::press(Key::DownArrow);
            true
        })),
        ("down", Box::new(|_, window, _| {
            if window.get_switcher_current() != 1 {
                return false;
            }
            headless::press(Key::UpArrow);
            true
        })),
        ("up", Box::new(|_, window, _| {
            if window.get_switcher_current() != 0 {
                return false;
            }
            check(true, "Up and Down move the selection");
            headless::type_text("mik");
            true
        })),
        ("typed", Box::new(move |_, window, elapsed| {
            if window.get_switcher_query() != "mik" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "agent:Mike", &format!("typing puts the matching agent first: {}", first(window)));
            shot(&out2, "switcher-01-search");
            headless::press(Key::Return);
            true
        })),
        ("agent chosen", Box::new(|app, window, _| {
            if window.get_switcher_open() || app.engine.borrow().selected_session() != "mike" || !report().composer_focused {
                return false;
            }
            check(true, "Enter opens the agent, ready to type");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("reopened", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_switcher_query().is_empty(), "the switcher reopens empty");
            headless::type_text("split right");
            true
        })),
        ("command", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "split right" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Split right", &format!("every term must match: {}", first(window)));
            headless::press(Key::Return);
            true
        })),
        ("split", Box::new(|app, window, _| {
            if window.get_switcher_open() || app.engine.borrow().panes().pane_count() != 2 {
                return false;
            }
            check(true, "choosing a command runs it");
            check(rows(window).iter().all(|r| r.stamp.is_empty()), "timestamps are off by default");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("hide", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("hide");
            true
        })),
        ("activity bar", Box::new(move |_, window, elapsed| {
            if window.get_switcher_query() != "hide" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let top: Vec<String> = window.get_switcher_rows().iter().take(3).map(|r| r.label.to_string()).collect();
            let at = top.iter().position(|l| l == "Activity bar");
            check(at.is_some(), &format!("\"hide\" finds the activity bar in the top three: {top:?}"));
            let row = window.get_switcher_rows().iter().find(|r| r.label == "Activity bar");
            check(row.as_ref().is_some_and(|r| r.detail.contains("far left")), "with its description under it");
            check(row.as_ref().is_some_and(|r| r.value == "Off"), &format!("and its value: {:?}", row.as_ref().map(|r| r.value.clone())));
            shot(&out3, "switcher-02-hide");
            window.invoke_switcher_moved(at.unwrap_or(0) as i32);
            headless::press(Key::Return);
            true
        })),
        // Ctrl+K again once the composer has the keyboard back: a key pressed
        // while the switcher is still handing it over has nowhere to go.
        ("rail shown", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || !window.get_nav_rail_visible() || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "Enter on it shows the activity bar");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("typo", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("colapse");
            true
        })),
        ("forgiven", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "colapse" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let top: Vec<String> = window.get_switcher_rows().iter().take(3).map(|r| r.label.to_string()).collect();
            check(top.iter().any(|l| l == "Activity bar"), &format!("the typo \"colapse\" still finds it: {top:?}"));
            let value = window.get_switcher_rows().iter().find(|r| r.label == "Activity bar").map(|r| r.value.to_string());
            check(value.as_deref() == Some("On"), &format!("now on: {value:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("settings", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("timestamps", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("timestamps");
            true
        })),
        ("toggle", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "timestamps" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Timestamps", &format!("a setting is found by its name: {}", first(window)));
            headless::press(Key::Return);
            true
        })),
        ("stamps", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || rows(window).iter().all(|r| r.stamp.is_empty()) || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "the setting applies at once");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("theme", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("reading theme");
            true
        })),
        ("picker", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "reading theme" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Reading theme", &format!("a setting with choices: {}", first(window)));
            let value = window.get_switcher_rows().row_data(0).map(|r| r.value.to_string()).unwrap_or_default();
            check(!value.is_empty(), &format!("shows the chosen one: {value:?}"));
            headless::press(Key::Return);
            true
        })),
        ("choices", Box::new(move |_, window, elapsed| {
            if !window.get_switcher_placeholder().starts_with("Reading theme") || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_switcher_open(), "Enter on it lists its choices in the switcher");
            let current = window.get_switcher_rows().row_data(window.get_switcher_current().max(0) as usize).map(|r| r.value.to_string());
            check(current.as_deref() == Some("Current"), &format!("starting on the current one: {current:?}"));
            shot(&out4, "switcher-03-picker");
            headless::press(Key::Escape);
            true
        })),
        ("picker escape", Box::new(|_, window, elapsed| {
            if window.get_switcher_placeholder().starts_with("Reading theme") || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_switcher_open(), "Escape in the choices goes back to everything, still open");
            headless::type_text("reading theme");
            true
        })),
        ("picker again", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "reading theme" || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press(Key::Return);
            true
        })),
        ("choose", Box::new(move |app, window, elapsed| {
            if !window.get_switcher_placeholder().starts_with("Reading theme") || elapsed < Duration::from_millis(200) {
                return false;
            }
            *theme_before.borrow_mut() = app.engine.borrow().reading_theme();
            let last = window.get_switcher_current() + 1 >= window.get_switcher_rows().row_count() as i32;
            headless::press(if last { Key::UpArrow } else { Key::DownArrow });
            headless::press(Key::Return);
            true
        })),
        ("theme chosen", Box::new(move |app, window, elapsed| {
            if window.get_switcher_open() || app.engine.borrow().reading_theme() == *theme_before2.borrow() || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "Enter on another choice applies it");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("font size", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("font size");
            true
        })),
        ("font size row", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "font size" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Font size", &format!("Ctrl+K has the font size: {}", first(window)));
            let value = window.get_switcher_rows().row_data(0).map(|r| r.value.to_string()).unwrap_or_default();
            check(value.ends_with("px · theme default"), &format!("at the theme's size: {value:?}"));
            headless::press(Key::Return);
            true
        })),
        ("font sizes", Box::new(|_, window, elapsed| {
            if !window.get_switcher_placeholder().starts_with("Font size") || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("18");
            true
        })),
        ("18 px", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "18" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:18 px", &format!("its sizes are listed: {}", first(window)));
            headless::press(Key::Return);
            true
        })),
        ("sized", Box::new(|app, window, elapsed| {
            let size = {
                let engine = app.engine.borrow();
                engine.font_override(&engine.reading_theme()).and_then(|f| f.size)
            };
            if window.get_switcher_open() || size != Some(18.0) || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "choosing 18 px sets the chat's font size");
            // A number steps from where it is: back to the theme's size, then +1.
            let size = || {
                let app = app_now();
                let engine = app.engine.borrow();
                let size = engine.font_override(&engine.reading_theme()).and_then(|f| f.size);
                size
            };
            let theme_size = {
                let engine = app.engine.borrow();
                clarp_core::reading_theme::theme(&engine.reading_theme()).get("fontPixelSize").and_then(|v| v.as_f64()).unwrap_or(15.0)
            };
            let Some(setting) = crate::catalogue::setting("font-size") else {
                check(false, "font-size is registered");
                return true;
            };
            check(setting.reset(&app_now(), window) && size().is_none(), "Delete's reset goes back to the theme's own size");
            setting.change(&app_now(), window, 1);
            check(size() == Some(theme_size + 1.0), &format!("+ from the theme's {theme_size} px is one larger: {:?}", size()));
            setting.change(&app_now(), window, -100);
            check(size() == Some(11.0), &format!("and the bottom is clamped at 11 px: {:?}", size()));
            setting.reset(&app_now(), window);
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("escape", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("closed", Box::new(|_, window, _| {
            if window.get_switcher_open() || !report().composer_focused {
                return false;
            }
            check(true, "Escape closes it and gives the composer the keyboard back");
            window.invoke_open_switcher();
            true
        })),
        ("outside", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            window.invoke_switcher_dismissed();
            check(!window.get_switcher_open(), "a click outside closes it");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check settings --out DIR`: Ctrl+, opens the surface with the Host's
/// status, the keyboard moves over the rows that do something, Space and
/// Left/Right change them, and Escape goes back to the chat.
fn settings_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    let out3 = out.clone();
    fn row(window: &crate::AppWindow, label: &str) -> Option<crate::SettingRow> {
        window.get_setting_rows().iter().find(|r| r.label == label)
    }
    fn current(window: &crate::AppWindow) -> String {
        window.get_setting_rows().row_data(window.get_setting_current() as usize).map(|r| r.label.to_string()).unwrap_or_default()
    }
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control], ",");
            true
        })),
        ("open", Box::new(move |app, window, _| {
            if window.get_surface() != "settings" || !window.get_settings_focused() || app.engine.borrow().host_status_loading() {
                return false;
            }
            check(window.get_keyboard_mode() == "SETTINGS", "Ctrl+, opens the settings with the keyboard in them");
            // The fake Host's health has no `ready`, which QML also shows as needing attention.
            check(row(window, "Diagnostics").is_some_and(|r| r.detail == "Needs attention"), &format!("the Host's diagnostics show: {:?}", row(window, "Diagnostics").map(|r| r.detail)));
            check(row(window, "Voice provider").is_some_and(|r| r.detail == "elevenlabs"), "and its voice provider");
            check(row(window, "TTS queue").is_some_and(|r| r.detail.contains("pending")), "and its speech queue");
            check(current(window) == "Timestamps", &format!("the first row that does something is current: {}", current(window)));
            let undescribed: Vec<String> = window
                .get_setting_rows()
                .iter()
                .filter(|r| {
                    r.kind != "section"
                        && r.kind != "info"
                        && (r.description.is_empty()
                            || (!matches!(r.id.as_str(), "edit-keymap" | "switcher") && crate::catalogue::setting(&r.id).is_none()))
                })
                .map(|r| r.label.to_string())
                .collect();
            check(undescribed.is_empty(), &format!("every setting says what it does: {undescribed:?}"));
            for id in ["nav-rail", "explorer", "shortcut-bar", "live-preview", "ui-scale", "double-press"] {
                check(window.get_setting_rows().iter().any(|r| r.id == id), &format!("{id} is a setting"));
            }
            shot(&out2, "settings-01");
            headless::press(" ");
            true
        })),
        ("toggled", Box::new(|app, window, _| {
            if !row(window, "Timestamps").is_some_and(|r| r.on) {
                return false;
            }
            check(app.prefs.borrow().timestamps, "Space switches the current row");
            headless::press(Key::DownArrow);
            headless::press(Key::DownArrow);
            headless::press(Key::DownArrow);
            true
        })),
        ("moved", Box::new(|_, window, _| {
            if current(window) != "Tool activity" {
                return false;
            }
            check(true, "Down skips section titles");
            headless::press(Key::RightArrow);
            true
        })),
        ("stepped", Box::new(|app, window, _| {
            if app.engine.borrow().activity_mode() != 1 {
                return false;
            }
            check(row(window, "Tool activity").is_some_and(|r| r.detail == "Always visible"), "Right steps a choice");
            headless::press("/");
            true
        })),
        ("search", Box::new(|_, window, _| {
            if !window.get_settings_search_focused() {
                return false;
            }
            check(window.get_keyboard_mode() == "SETTINGS-SEARCH", "/ goes to the search");
            headless::type_text("hide");
            true
        })),
        ("found", Box::new(move |_, window, elapsed| {
            if window.get_settings_query() != "hide" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let labels: Vec<String> = window.get_setting_rows().iter().map(|r| r.label.to_string()).collect();
            check(labels.first().map(String::as_str) == Some("Activity bar"), &format!("\"hide\" puts the activity bar first: {labels:?}"));
            check(labels.len() < 12, &format!("and leaves out what does not match: {} rows", labels.len()));
            shot(&out3, "settings-02-search");
            headless::press(Key::Return);
            true
        })),
        ("results", Box::new(|_, window, _| {
            if !window.get_settings_focused() {
                return false;
            }
            check(current(window) == "Activity bar", &format!("Enter goes to the best match: {}", current(window)));
            headless::press(" ");
            true
        })),
        ("rail toggled", Box::new(|_, window, _| {
            if !window.get_nav_rail_visible() {
                return false;
            }
            check(row(window, "Activity bar").is_some_and(|r| r.on), "Space shows the activity bar, the search kept");
            headless::press(Key::Delete);
            true
        })),
        ("rail reset", Box::new(|_, window, _| {
            if window.get_nav_rail_visible() {
                return false;
            }
            check(row(window, "Activity bar").is_some_and(|r| !r.on), "Delete puts its default back: the activity bar hides");
            window.invoke_focus_settings_search();
            true
        })),
        ("clear", Box::new(|_, window, _| {
            if !window.get_settings_search_focused() {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("cleared", Box::new(|_, window, _| {
            if !window.get_settings_query().is_empty() || !window.get_settings_focused() {
                return false;
            }
            check(row(window, "Diagnostics").is_some(), "Escape in the search brings every row back");
            headless::press("/");
            true
        })),
        ("colapse", Box::new(|_, window, _| {
            if !window.get_settings_search_focused() {
                return false;
            }
            headless::type_text("colapse");
            true
        })),
        ("forgiven", Box::new(|_, window, elapsed| {
            if window.get_settings_query() != "colapse" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let labels: Vec<String> = window.get_setting_rows().iter().take(3).map(|r| r.label.to_string()).collect();
            check(labels.iter().any(|l| l == "Activity bar"), &format!("the typo \"colapse\" finds it too: {labels:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("list", Box::new(|_, window, _| {
            if !window.get_settings_focused() {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("back", Box::new(|_, window, _| {
            if window.get_surface() != "chats" || !report().composer_focused {
                return false;
            }
            check(true, "Escape goes back to the chat, ready to type");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check keymap --out DIR`: Ctrl+Alt+, opens the editor; from its keys
/// alone, next agent gets Ctrl+J (taken over from next attention) and a
/// double press of Right, a reserved key is refused, and both work: Ctrl+J
/// from the composer, Right Right from the chat, while a single Right
/// keeps moving the composer's cursor. The second pass (`restart`) is the
/// app started again on the same settings.
fn keymap_check(out: String) {
    use slint::platform::Key;
    if std::env::var("CLARP_CHECK_PASS").as_deref() == Ok("restart") {
        return keymap_restart_check();
    }
    let out2 = out.clone();
    fn current(window: &crate::AppWindow) -> Option<crate::KeymapRow> {
        window.global::<crate::KeymapBridge>().get_rows().iter().find(|r| r.current)
    }
    fn bar(window: &crate::AppWindow) -> Vec<String> {
        window.get_hints().iter().map(|h| format!("{} {}", h.keys, h.label).trim().to_owned()).collect()
    }
    fn selected() -> String {
        app_now().engine.borrow().selected_session().to_owned()
    }
    let first = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let (first2, first3, first4, first5) = (first.clone(), first.clone(), first.clone(), first.clone());
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control, Key::Alt], ",");
            true
        })),
        ("open", Box::new(|_, window, elapsed| {
            if window.get_overlay() != "keymap" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.global::<crate::KeymapBridge>().get_rows().row_count() > 0 && window.global::<crate::KeymapBridge>().get_context() == "Everywhere", "Ctrl+Alt+, opens the key bindings, everywhere first");
            check(window.global::<crate::KeymapBridge>().get_profile().contains("\"version\": 2"), "with the profile");
            check(bar(window).iter().any(|h| h == "Enter Add key") && !bar(window).iter().any(|h| h.ends_with("Reset")), &format!("the bar has the editor's keys that work: {:?}", bar(window)));
            headless::press("/");
            headless::type_text("next agent");
            headless::press(Key::Return);
            true
        })),
        ("found", Box::new(|_, window, _| {
            if current(window).is_none_or(|r| r.action != "next-agent") {
                return false;
            }
            check(true, "/ finds Next agent");
            headless::press(Key::Return);
            true
        })),
        ("capturing", Box::new(|_, window, _| {
            if !window.global::<crate::KeymapBridge>().get_status().contains("Press a key") {
                return false;
            }
            check(bar(window).iter().any(|h| h == "Esc Cancel"), "Enter waits for a key");
            headless::press_with(&[Key::Control], "j");
            true
        })),
        ("clash", Box::new(|_, window, _| {
            if window.global::<crate::KeymapBridge>().get_error().is_empty() {
                return false;
            }
            let error = window.global::<crate::KeymapBridge>().get_error();
            check(error.contains("Ctrl+J already runs Next attention in Everywhere"), &format!("the clash is shown: {error}"));
            check(bar(window).iter().any(|h| h == "Enter Take it over"), "and how to resolve it");
            headless::press(Key::Return);
            true
        })),
        ("taken", Box::new(|_, window, _| {
            if current(window).is_none_or(|r| !r.keys.contains("Ctrl+J")) {
                return false;
            }
            check(window.global::<crate::KeymapBridge>().get_error().is_empty() && current(window).is_some_and(|r| r.custom), "Enter takes Ctrl+J over");
            headless::press(Key::Return);
            true
        })),
        ("capture double", Box::new(|_, window, _| {
            if !window.global::<crate::KeymapBridge>().get_status().contains("Press a key") {
                return false;
            }
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("double", Box::new(|_, window, _| {
            if current(window).is_none_or(|r| !r.keys.contains("Right ×2")) {
                return false;
            }
            let keys = current(window).map(|r| r.keys.to_string()).unwrap_or_default();
            check(keys == "Ctrl+J  ·  Right ×2", &format!("Right twice quickly is a double press, kept beside Ctrl+J: {keys}"));
            headless::press(Key::Return);
            true
        })),
        ("reserved capture", Box::new(|_, window, _| {
            if !window.global::<crate::KeymapBridge>().get_status().contains("Press a key") {
                return false;
            }
            headless::press_with(&[Key::Control], "v");
            true
        })),
        ("reserved", Box::new(move |_, window, elapsed| {
            if !window.global::<crate::KeymapBridge>().get_error().contains("reserved") || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, &format!("a text editing key is refused: {}", window.global::<crate::KeymapBridge>().get_error()));
            shot(&out2, "keymap-01");
            headless::press(Key::Escape);
            true
        })),
        ("closed", Box::new(move |app, window, _| {
            if !window.get_overlay().is_empty() || !report().composer_focused {
                return false;
            }
            let saved = app.engine.borrow().settings().get("keymap/bindings").cloned().unwrap_or_default();
            check(saved["next-agent"]["main"]["add"] == serde_json::json!(["Ctrl+J", "Right Right"]), &format!("both bindings are kept in settings: {saved}"));
            check(saved["next-attention"]["main"]["remove"] == serde_json::json!(["Ctrl+J"]), "next attention gave Ctrl+J up");
            *first.borrow_mut() = selected();
            headless::press_with(&[Key::Control], "j");
            true
        })),
        ("ctrl+j", Box::new(move |_, _window, _| {
            if selected() == *first2.borrow() {
                return false;
            }
            check(report().composer_focused, &format!("Ctrl+J goes from {} to the next agent, {}, the keyboard still in the composer", first2.borrow(), selected()));
            headless::type_text("ab");
            headless::press(Key::LeftArrow);
            headless::type_text("X");
            headless::press(Key::RightArrow);
            headless::type_text("Y");
            true
        })),
        ("typed", Box::new(|_, _window, _| {
            if app_now().active_draft() != "aXbY" {
                return false;
            }
            check(true, "a single Right moves the composer's cursor, at once");
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("composer double", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            check(selected() != *first3.borrow() && app_now().active_draft() == "aXbY", "Right Right in the composer only moves the cursor");
            headless::press(Key::Escape);
            true
        })),
        ("chat", Box::new(|_, window, _| {
            if window.get_keyboard_mode() != "CHAT" {
                return false;
            }
            headless::press(Key::RightArrow);
            true
        })),
        ("single right", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT" && selected() != *first4.borrow(), "a single Right in the chat jumps nowhere");
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("right right", Box::new(move |_, window, _| {
            if selected() != *first5.borrow() {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT", "Right Right in the chat goes to the next agent, the keyboard still in the chat");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("switcher", Box::new(|_, window, _| {
            if !window.get_switcher_open() {
                return false;
            }
            headless::type_text("next agent");
            true
        })),
        ("switcher key", Box::new(|_, window, _| {
            let Some(row) = window.get_switcher_rows().iter().find(|r| r.label == "Next agent") else { return false };
            check(row.key == "Ctrl+J", &format!("the switcher shows the user's key: {:?}", row.key));
            headless::press(Key::Escape);
            true
        })),
        ("larger", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            // Ctrl+= zooms the chat; the window's scale is Ctrl+Alt+PageUp.
            headless::press_with(&[Key::Control, Key::Alt], Key::PageUp);
            true
        })),
        ("scaled", Box::new(|app, window, _| {
            let scale = window.window().scale_factor();
            if (scale - 1.2).abs() > 0.01 {
                return false;
            }
            check(app.engine.borrow().settings().get("appearance/uiScale").and_then(|v| v.as_f64()) == Some(1.2), "Ctrl+Alt+PageUp scales the interface up a step, and keeps it");
            headless::press_with(&[Key::Control, Key::Alt], "0");
            true
        })),
        ("reset", Box::new(|_, window, _| {
            if (window.window().scale_factor() - 1.15).abs() > 0.01 {
                return false;
            }
            check(true, "Ctrl+Alt+0 resets it to the Qt app's 1.15");
            true
        })),
    ];
    run_stages(stages);
}

/// The keymap check's second pass: the same settings, a new app.
fn keymap_restart_check() {
    use slint::platform::Key;
    let first = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let (first2, first3) = (first.clone(), first.clone());
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(move |app, _window, _| {
            let engine = app.engine.borrow();
            let open = engine.conversation(engine.selected_session()).is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            let saved = engine.settings().get("keymap/bindings").cloned().unwrap_or_default();
            check(saved["next-agent"]["main"]["add"] == serde_json::json!(["Ctrl+J", "Right Right"]), &format!("the bindings survive a restart: {saved}"));
            *first.borrow_mut() = engine.selected_session().to_owned();
            drop(engine);
            headless::press_with(&[Key::Control], "j");
            true
        })),
        ("ctrl+j", Box::new(move |app, _window, _| {
            if app.engine.borrow().selected_session() == first2.borrow().as_str() {
                return false;
            }
            check(true, "Ctrl+J goes to the next agent after a restart");
            headless::press(Key::Escape);
            true
        })),
        ("chat", Box::new(|_, window, _| {
            if window.get_keyboard_mode() != "CHAT" {
                return false;
            }
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("right right", Box::new(move |app, _window, _| {
            if app.engine.borrow().selected_session() != first3.borrow().as_str() {
                return false;
            }
            check(true, "and Right Right back again");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check voice --out DIR`: a clip waiting for the opened chat plays
/// (silently: `CLARP_AUDIO_OUTPUT=null`) and is acknowledged, Talk records
/// the fixture "microphone", and the dictation is sent with its ids.
fn voice_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    fn acks() -> Vec<String> {
        posts("/clips/ack").iter().map(|a| a["body"]["status"].as_str().unwrap_or_default().to_owned()).collect()
    }
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            window.invoke_chat_chosen("mike".into());
            true
        })),
        ("clip played", Box::new(|_, _window, _| {
            let acks = acks();
            if !acks.iter().any(|s| s == "play-ok") {
                return false;
            }
            check(acks == ["queued", "play-start", "play-ok"], &format!("a clip waiting for the chat is queued, played and acknowledged in order: {acks:?}"));
            headless::press_with(&[Key::Control, Key::Shift], " ");
            true
        })),
        ("recording", Box::new(move |_, _window, _| {
            let recording = crate::platform::audio::with(|audio| audio.recording()).unwrap_or(false);
            if !recording || !view().recording {
                return false;
            }
            check(true, "Ctrl+Shift+Space records for the open chat");
            shot(&out2, "voice-01-recording");
            true
        })),
        ("recorded", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            headless::press_with(&[Key::Control, Key::Shift], " ");
            true
        })),
        ("sent", Box::new(|_, _window, _| {
            let Some(send) = sends().into_iter().find(|s| s["body"]["text"] == "dictated words") else { return false };
            let transcribe = posts("/transcribe").pop().unwrap_or_default();
            check(transcribe["body"]["riff"] == "RIFF" && transcribe["body"]["size"].as_u64().unwrap_or(0) > 1000, "the recording goes to /transcribe as WAV");
            check(
                send["body"]["session"] == "mike" && send["body"]["trace_id"] == "trace-dictation" && send["body"]["transcription_id"] == transcribe["body"]["transcription_id"],
                &format!("the dictation is sent to its chat with its trace and transcription ids: {}", send["body"]),
            );
            check(!view().recording && view().transcribing == 0, "recording and transcribing end");
            true
        })),
        ("mpris", Box::new(|_, _window, _| {
            // The check's own private session bus (dbus-run-session), never the user's.
            let property = |interface: &str, name: &str| {
                std::process::Command::new("dbus-send")
                    .args(["--session", "--print-reply", &format!("--dest=org.mpris.MediaPlayer2.Clarp.instance{}", std::process::id()),
                           "/org/mpris/MediaPlayer2", "org.freedesktop.DBus.Properties.Get", &format!("string:{interface}"), &format!("string:{name}")])
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    .unwrap_or_default()
            };
            let identity = property("org.mpris.MediaPlayer2", "Identity");
            if identity.is_empty() {
                return false;
            }
            check(identity.contains("\"Pod\""), "the voice is a media player on the session bus");
            check(property("org.mpris.MediaPlayer2.Player", "PlaybackStatus").contains("\"Stopped\""), "stopped once the clip ended");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check desktop --out DIR`: a reply in a chat that is not open raises
/// a notification (recorded: `CLARP_TEST_NOTIFY_LOG`), and someone typing
/// at the window is reported as present (`CLARP_TEST_FOREGROUND`). With the
/// Host's notifications per event: one popup per id, the chat's newer one
/// replacing the older, none when the Host says no or the chat is on
/// screen, a question's answers as buttons, the popup closed when the chat
/// is read elsewhere, an answer from a popup held for Undo and taken back,
/// a failed turn in its card's words with Try again, a question answered on
/// another device closing its popup,
/// Mark read told to the Host, the NOTIFICATIONS settings and a contact's
/// choices per event.
fn desktop_check(out: String) {
    fn notifications() -> Vec<serde_json::Value> {
        let Some(path) = std::env::var_os("CLARP_TEST_NOTIFY_LOG") else { return Vec::new() };
        std::fs::read_to_string(path).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
    fn popups() -> Vec<serde_json::Value> {
        notifications().into_iter().filter(|n| n.get("title").is_some()).collect()
    }
    fn send(event: serde_json::Value) {
        check(control("/__control/event", &event).is_ok(), &format!("the Host sends {}", event["notification_id"]));
    }
    let (out2, out3, out4) = (out.clone(), out.clone(), out.clone());
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, window, elapsed| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            // The desktop services start a second after launch.
            if !open || elapsed < Duration::from_millis(1500) || app.engine.borrow().notification_settings().is_none() {
                return false;
            }
            window.invoke_chat_chosen("mike".into());
            let event = serde_json::json!({"type": "user-notification", "session": "rachel", "persona": "Rachel", "preview": "Echo from Rachel", "order_epoch":"one", "event_at_ms":1, "event_seq":1});
            check(control("/__control/event", &event).is_ok(), "the Host says Rachel replied");
            true
        })),
        ("notified", Box::new(|_, _window, _| {
            let shown = popups();
            if shown.is_empty() {
                return false;
            }
            check(shown[0]["title"].as_str().is_some_and(|t| t.contains("Rachel")) && shown[0]["body"] == "Echo from Rachel", &format!("a reply in a chat that is not open is notified: {shown:?}"));
            check(shown[0]["category"] == "im.received" && shown[0]["session"] == "rachel", &format!("as a message from the chat: {}", shown[0]));
            check(shown[0]["actions"] == serde_json::json!(["default", "mark-read", "mute", "settings"]), &format!("with Open, Mark read, Mute and Settings: {}", shown[0]["actions"]));
            headless::type_text("x");
            true
        })),
        ("present", Box::new(|_, _window, _| {
            let reports = posts("/desktop-presence");
            let Some(active) = reports.iter().find(|r| r["body"]["active"] == true) else { return false };
            check(active["body"]["instance_id"].as_str().is_some_and(|i| !i.is_empty()), "someone typing at the window is reported present");
            check(!posts("/application-activity").is_empty(), "and the window's activity with it");
            let rachel = |id: &str, event: &str, alert: bool, preview: &str| serde_json::json!({
                "type": "user-notification", "event": event, "alert": alert, "unread": true, "notification_id": id, "order_epoch":"one", "event_at_ms":1, "event_seq":2,
                "session": "rachel", "agent_id": "a1", "persona": "Rachel", "preview": preview, "message_id": format!("m-{id}"),
            });
            send(rachel("pn-2", "reply", true, "Second reply"));
            send(rachel("pn-2", "reply", true, "Second reply again"));
            send(rachel("pn-3", "reply", false, "Turned off"));
            let mut asked = rachel("decision-d1", "needs_you", true, "Ship it?");
            asked["decision_id"] = "d1".into();
            asked["response_type"] = "single_choice".into();
            asked["options"] = serde_json::json!([{"id": "a", "label": "Now"}, {"id": "b", "label": "Tomorrow"}]);
            send(asked);
            // The chat on screen, in a window that has the keyboard.
            send(serde_json::json!({"type": "user-notification", "event": "reply", "alert": true, "notification_id": "pn-mike",
                                    "session": "mike", "agent_id": "a2", "persona": "Mike", "preview": "On screen"}));
            // An older Host's notification that marks nothing unread.
            send(serde_json::json!({"type": "user-notification", "unread": false, "notification_id": "pn-read",
                                    "session": "rachel", "agent_id": "a1", "persona": "Rachel", "preview": "Already read"}));
            true
        })),
        ("per event", Box::new(|_, _window, elapsed| {
            let shown = popups();
            if shown.len() < 3 || elapsed < Duration::from_millis(1500) {
                return false;
            }
            let bodies: Vec<&str> = shown.iter().filter_map(|n| n["body"].as_str()).collect();
            check(bodies == ["Echo from Rachel", "Second reply", "Ship it?"], &format!("one popup per id, none the Host turned off, read or on screen: {bodies:?}"));
            check(shown[1]["replaces"] == true && shown[1]["message_id"] == "m-pn-2", &format!("a newer reply replaces the chat's popup and opens at its message: {}", shown[1]));
            check(shown[2]["actions"] == serde_json::json!(["default", "choice:a", "choice:b", "mark-read", "mute", "settings"]), &format!("a question's answers are its first buttons: {}", shown[2]["actions"]));
            check(shown[2]["sound"] == false, "no sound while Sound is off");
            check(control("/__control/event", &serde_json::json!({"type": "chat-read", "session": "rachel", "agent_id": "a1", "order_epoch":"one", "read_through_ms":1, "read_through_seq":2})).is_ok(), "the chat is read on another device");
            true
        })),
        ("closed", Box::new(|_, _window, _| {
            if !notifications().iter().any(|n| n["closed"] == "rachel") {
                return false;
            }
            check(true, "a chat read elsewhere closes its popup");
            send(serde_json::json!({"type": "user-notification", "event": "reply", "alert": true, "unread": true, "notification_id": "pn-4", "order_epoch":"one", "event_at_ms":1, "event_seq":3,
                                    "session": "rachel", "agent_id": "a1", "persona": "Rachel", "preview": "Fourth"}));
            true
        })),
        ("answer", Box::new(|app, _window, _| {
            if !popups().iter().any(|n| n["body"] == "Fourth") {
                return false;
            }
            let item = serde_json::json!({"id": "d1", "decision_id": "d1", "artifact_id": "q-d1", "revision": 3, "session": "rachel",
                                          "agent_name": "Rachel", "title": "Ship it?", "response_type": "single_choice"});
            if !app.engine.borrow().attention_items().iter().any(|i| i["decision_id"] == "d1") {
                check(control("/__control/attention", &serde_json::json!({"items": [item]})).is_ok(), "the question is in Updates");
                return false;
            }
            // Now, the question's first answer, from its popup.
            crate::platform::desktop::act_on("rachel", "", "d1", "single_choice", "choice:a");
            true
        })),
        ("answered", Box::new(|_, _window, _| {
            let resolved = posts("/decisions/d1/resolve");
            let Some(answered) = popups().into_iter().find(|n| n["body"].as_str().is_some_and(|b| b.starts_with("You answered"))) else { return false };
            check(resolved.first().is_some_and(|r| r["body"]["undo_ms"] == 8000 && r["body"]["answer"]["option_id"] == "a"), &format!("an answer from a popup is held for Undo: {resolved:?}"));
            // The pressed popup closed; the next says what was answered.
            check(answered["body"] == "You answered Now" && answered["actions"][1] == "choice:undo", &format!("the chat's popup says what was answered and offers Undo: {answered}"));
            crate::platform::desktop::act_on("rachel", "", "d1", "answered", "choice:undo");
            true
        })),
        ("undone", Box::new(|_, _window, _| {
            let asked_again = popups().iter().filter(|n| n["body"] == "Ship it?").count() == 2;
            if posts("/decisions/d1/undo").is_empty() || !asked_again {
                return false;
            }
            check(posts("/decisions/d1/undo")[0]["body"] == serde_json::json!({"expected_revision": 4}), "Undo names the held answer's revision");
            check(true, "Undo brings the question back as a popup");
            true
        })),
        ("failed", Box::new(|_, _window, _| {
            send(serde_json::json!({"type": "user-notification", "event": "failed", "alert": true, "unread": true, "notification_id": "failed-t1",
                                    "session": "rachel", "agent_id": "a1", "persona": "Rachel", "message_id": "m-f1",
                                    "error_code": "connection", "body_loc_key": "error.connection", "body_loc_args": ["Claude"],
                                    "body": "Lost the connection.", "primary_action": "retry"}));
            true
        })),
        ("retry", Box::new(|_, _window, _| {
            let Some(failed) = popups().into_iter().find(|n| n["message_id"] == "m-f1") else { return false };
            check(failed["body"] == "Lost the connection to Claude, and the Host's retries did not get through. Try again.",
                  &format!("a failed turn says its card's sentence: {}", failed["body"]));
            check(failed["actions"][1] == "failure:retry", &format!("with its action beside Open: {}", failed["actions"]));
            crate::platform::desktop::act_on("rachel", "m-f1", "", "", "failure:retry");
            true
        })),
        ("retried", Box::new(|_, _window, _| {
            let Some(retry) = posts("/turn-retry").first().cloned() else { return false };
            check(retry["body"] == serde_json::json!({"session": "rachel", "message_id": "m-f1"}), &format!("Try again sends the message again: {}", retry["body"]));
            true
        })),
        ("asked on a card", Box::new(|_, _window, _| {
            let card = serde_json::json!({"artifact_id": "q-end", "type": "question", "status": "active", "session": "rachel", "title": "Deploy now?",
                                          "decision": {"decision_id": "d-end", "status": "pending", "revision": 1, "response_type": "approval"}});
            check(control("/__control/artifact-update", &serde_json::json!({"add": [card], "session": "rachel"})).is_ok(), "the Host has a question card");
            send(serde_json::json!({"type": "user-notification", "event": "needs_you", "alert": true, "unread": false, "notification_id": "decision-d-end",
                                    "session": "rachel", "agent_id": "a1", "persona": "Rachel", "preview": "Deploy now?",
                                    "decision_id": "d-end", "artifact_id": "q-end", "response_type": "approval", "revision": 1,
                                    "options": [{"id": "accepted", "label": "Deploy"}, {"id": "rejected", "label": "Wait"}]}));
            true
        })),
        ("answered elsewhere", Box::new(|_, _window, _| {
            let Some(asked) = popups().into_iter().find(|n| n["body"] == "Deploy now?") else { return false };
            check(asked["actions"][1] == "choice:accepted" && asked["actions"][2] == "choice:rejected", &format!("an approval offers the card's words: {}", asked["actions"]));
            // Another device answers the card: the Host says the card changed.
            let answered = serde_json::json!({"decision_id": "d-end", "status": "accepted", "revision": 2, "response_type": "approval"});
            check(control("/__control/artifact-update", &serde_json::json!({"id": "q-end", "set": {"decision": answered, "status": "completed"}, "session": "rachel"})).is_ok(), "the question is answered on another device");
            true
        })),
        ("question closed", Box::new(|_, _window, _| {
            if !notifications().iter().any(|n| n["closed_decision"] == "d-end") {
                return false;
            }
            check(true, "a question answered elsewhere closes its popup");
            true
        })),
        ("mark read", Box::new(|app, _window, _| {
            if popups().len() < 4 {
                return false;
            }
            app.engine.borrow_mut().set_agent_notification_event("rachel", "reply", Some(false));
            crate::platform::desktop::act_on("rachel", "m-pn-4", "", "", "mark-read");
            true
        })),
        ("marked", Box::new(|app, _window, _| {
            let read = posts("/chat-read");
            let set = posts("/notification-settings");
            let follows = app.engine.borrow().notification_settings().is_some_and(|s| s.agent_choice("a1", "reply") == Some(false) && s.version > 1);
            if read.is_empty() || set.is_empty() || !follows {
                return false;
            }
            check(read[0]["body"]["session"] == "rachel", &format!("Mark read tells the Host: {}", read[0]["body"]));
            check(set[0]["body"] == serde_json::json!({"agent": "a1", "events": {"reply": false}}), &format!("a contact's choice goes to the Host: {}", set[0]["body"]));
            check(app.engine.borrow().roster().find("rachel").is_some_and(|a| a.unread), "the unordered Host receipt preserves the unread failure");
            if let Some(app) = crate::app()
                && let Some(window) = crate::window()
            {
                crate::profile_view::open(&app, &window, "rachel");
            }
            true
        })),
        ("contact", Box::new(|_, window, elapsed| {
            let bridge = window.global::<crate::ProfileBridge>();
            if bridge.get_notify_events().row_count() == 0 || elapsed < Duration::from_millis(400) {
                return false;
            }
            // The keyboard on the last event's choice brings the card into view.
            bridge.set_cursor(format!("notify:{}", bridge.get_notify_events().row_count() - 1).into());
            true
        })),
        ("contact shown", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            let bridge = window.global::<crate::ProfileBridge>();
            let events = bridge.get_notify_events();
            let info = bridge.get_info();
            check(info.notify_shown && info.notify_preset == 3, &format!("a contact with its own choices is Custom: {}", info.notify_preset));
            let reply = events.iter().find(|e| e.id == "reply");
            check(reply.as_ref().is_some_and(|e| e.index == 2), "the contact's profile shows Replies off");
            check(events.iter().any(|e| e.id == "job_done" && e.index == 0 && e.choices.row_data(0).is_some_and(|c| c.contains("Off"))), "and Default naming the owner's choice");
            shot(&out2, "desktop-notifications-contact-custom");
            bridge.invoke_set_notify_preset(1);
            true
        })),
        ("preset", Box::new(move |app, window, elapsed| {
            let needs_me = app.engine.borrow().notification_settings().is_some_and(|s| s.preset("a1", false) == clarp_core::notify_events::Preset::NeedsMe);
            let info = window.global::<crate::ProfileBridge>().get_info();
            if !needs_me || info.notify_preset != 1 || elapsed < Duration::from_millis(500) {
                return false;
            }
            window.global::<crate::ProfileBridge>().set_cursor("notify-customize".into());
            let last = posts("/notification-settings").last().cloned().unwrap_or_default();
            check(last["body"]["events"]["needs_you"] == true && last["body"]["events"]["failed"] == true && last["body"]["events"]["update"] == false,
                  &format!("Only when it needs me sets the contact's choices on the Host: {}", last["body"]));
            true
        })),
        ("preset shown", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            let info = window.global::<crate::ProfileBridge>().get_info();
            check(info.notify_preset == 1, "the profile shows Only when it needs me");
            shot(&out3, "desktop-notifications-contact");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("settings", Box::new({
            let mut pressed = false;
            move |_, window, elapsed| {
                if window.get_surface() == "settings" {
                    return true;
                }
                // Once, after the profile has closed.
                if !pressed && elapsed > Duration::from_millis(300) {
                    crate::platform::desktop::act_on("rachel", "", "", "", "settings");
                    pressed = true;
                }
                false
            }
        })),
        ("searched", Box::new(move |_, window, elapsed| {
            let rows: Vec<crate::SettingRow> = window.get_setting_rows().iter().collect();
            if elapsed < Duration::from_millis(500) || !rows.iter().any(|r| r.id == "notify-reply") {
                return false;
            }
            let current = rows.get(window.get_setting_current().max(0) as usize).map(|r| r.id.to_string()).unwrap_or_default();
            check(window.get_settings_query() == "notifications" && current == "notify-reply", &format!("a popup's Settings opens the notification settings: {current}"));
            let ids = ["notify-reply", "notify-needs-you", "notify-job-done", "desktop-notifications", "notification-sound", "pause-mobile-push"];
            check(ids.iter().all(|id| rows.iter().any(|r| r.id == *id)), "with every switch of the section");
            check(rows.iter().find(|r| r.id == "notify-job-done").is_some_and(|r| !r.on), "a background job is off by default");
            shot(&out4, "desktop-notifications-settings");
            crate::settings_view::cancel_search(&app_now(), window);
            true
        })),
        ("section", Box::new(|app, window, _| {
            if !window.get_settings_query().is_empty() {
                return false;
            }
            // Search spans both scopes. Clearing it returns to This Computer.
            let local = ["desktop-notifications", "notification-sound", "pause-mobile-push"];
            let host = ["notify-reply", "notify-needs-you", "notify-job-done"];
            for (scope, expected, excluded) in [("client", local, host), ("host", host, local)] {
                if scope == "host" {
                    crate::settings_view::scope_chosen(app, window, scope);
                }
                let rows: Vec<_> = window.get_setting_rows().iter().collect();
                let section = rows.iter().position(|r| r.kind == "section" && r.label.to_uppercase().contains("NOTIFICATIONS"));
                let order = expected.map(|id| rows.iter().position(|r| r.id == id && r.scope == scope));
                check(window.get_settings_scope() == scope && section.is_some_and(|start| {
                    let end = (start + 1..rows.len()).find(|&i| rows[i].kind == "section").unwrap_or(rows.len());
                    order.iter().all(|i| i.is_some_and(|i| start < i && i < end)) && order.windows(2).all(|w| w[0] < w[1])
                }), &format!("NOTIFICATIONS lists the {scope} switches in order: {order:?} after {section:?}"));
                check(!rows.iter().any(|r| excluded.contains(&r.id.as_str())), &format!("{scope} excludes the other scope's switches"));
            }
            true
        })),
    ];
    run_stages(stages);
}

/// `--check instance` (with `CLARP_TEST_INSTANCE=1`): a second launch of
/// this desktop hands its arguments to this window and exits at once.
fn instance_check(_out: String) {
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            let started = Instant::now();
            let second = std::env::current_exe()
                .and_then(|exe| std::process::Command::new(exe).args(["--new-agent", "--backend", "codex"]).output());
            match second {
                Ok(output) => check(
                    output.status.success() && started.elapsed() < Duration::from_secs(3),
                    &format!("a second launch hands over and exits in {} ms (status {})", started.elapsed().as_millis(), output.status),
                ),
                Err(error) => check(false, &format!("the second launch did not run: {error}")),
            }
            true
        })),
        ("forwarded", Box::new(|app, _window, _| {
            let Some(request) = app.launch.borrow().clone() else { return false };
            check(request.backend == "codex", &format!("this window takes the launch it was handed: {request:?}"));
            true
        })),
    ];
    run_stages(stages);
}

/// `--check diagnostics` (with `CLARP_STALL_THRESHOLD_MS` and
/// `CLARP_STALL_LOG`): blocking the UI thread is caught with its stack.
fn diagnostics_check(_out: String) {
    let stages: Vec<Stage> = vec![
        ("started", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(1600) {
                return false;
            }
            // Block the UI thread past the threshold, as a slow handler would.
            std::thread::sleep(Duration::from_millis(600));
            true
        })),
        ("caught", Box::new(|_, _window, elapsed| {
            let log = std::env::var_os("CLARP_STALL_LOG").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
            if !log.contains("-- stall ended") {
                return elapsed < Duration::from_secs(5) || {
                    check(false, &format!("no stall logged: {log:?}"));
                    true
                };
            }
            check(log.contains("== stall at") && log.contains("diagnostics_check"), "a blocked UI thread is logged with the stack that blocked it");
            crate::platform::diagnostics::log_memory();
            true
        })),
    ];
    run_stages(stages);
}

/// `--check preview` (with `CLARP_TEST_PREVIEW_FIXTURE=1`): a newer preview
/// build shows a banner, Ctrl+Alt+U asks to reopen on it, and the versions
/// panel lists the builds and pins one with Enter.
fn preview_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    let stages: Vec<Stage> = vec![
        ("banner", Box::new(move |_, window, elapsed| {
            let preview = window.global::<crate::PreviewBridge>();
            if !preview.get_enabled() || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(preview.get_update_label() == "v1.1.3 · abcd1234", &format!("a newer installed build is offered: {:?}", preview.get_update_label()));
            shot(&out2, "preview-01-banner");
            headless::press_with(&[Key::Control, Key::Alt], "u");
            true
        })),
        ("update asked", Box::new(|_, window, _| {
            let preview = window.global::<crate::PreviewBridge>();
            if preview.get_notice().is_empty() {
                return false;
            }
            check(preview.get_notice() == "Fixture captured restart request", "Ctrl+Alt+U asks to reopen on the newer build");
            window.invoke_run_command("preview-versions".into());
            true
        })),
        ("panel", Box::new(|_, window, elapsed| {
            if window.get_overlay() != "preview" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let preview = window.global::<crate::PreviewBridge>();
            let labels: Vec<String> = preview.get_versions().iter().map(|v| v.label.to_string()).collect();
            check(labels.len() == 2 && labels[0].contains("installed") && labels[1].contains("running"), &format!("the panel lists the builds: {labels:?}"));
            headless::press(Key::DownArrow);
            headless::press(Key::Return);
            true
        })),
        ("pinned", Box::new(|_, window, _| {
            if window.global::<crate::PreviewBridge>().get_current() != 1 {
                return false;
            }
            check(true, "Down and Enter choose a build");
            headless::press(Key::Escape);
            true
        })),
        ("closed", Box::new(|_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(true, "Escape closes the panel");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check connection --out DIR`: the Host button opens the connection
/// page, a wrong token is refused, the right one connects, a one-time code
/// pairs (the keyring stays off), and Ctrl+B hides and shows the sidebar.
fn connection_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    fn base() -> String {
        std::env::var("CLARP_BASE_URL").unwrap_or_default()
    }
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|app, window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            window.invoke_run_command("connection".into());
            true
        })),
        ("open", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "connection" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.global::<crate::ConnectionBridge>().get_base_url() == clarp_core::settings::normalized_base_url(&base()), "the page shows this Host");
            shot(&out2, "connection-01");
            window.global::<crate::ConnectionBridge>().invoke_connect_host(base().into(), "wrong-token".into());
            true
        })),
        ("refused", Box::new(|app, _window, _| {
            if app.engine.borrow().connection_state() != "unauthorized" {
                return false;
            }
            check(true, "a wrong token is refused");
            crate::window().expect("window").global::<crate::ConnectionBridge>().invoke_connect_host(base().into(), "probe-token".into());
            true
        })),
        ("connected", Box::new(|app, _window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(true, "the right token connects");
            crate::window().expect("window").global::<crate::ConnectionBridge>().invoke_pair_host(base().into(), "123456".into());
            true
        })),
        ("paired", Box::new(|app, window, elapsed| {
            let authorized = requests("GET", "/server-info").iter().any(|r| r["authorization"] == "Bearer cld_probe_paired_device");
            if !authorized || app.engine.borrow().connection_state() != "live" || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(true, "a one-time code pairs this desktop and connects with its device token");
            check(!window.global::<crate::ConnectionBridge>().get_stored_credential(), "with the keyring off, nothing is stored");
            headless::press(Key::Escape);
            true
        })),
        ("closed", Box::new(|_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(window.get_sidebar_visible(), "the sidebar shows");
            if let Some(app) = crate::app() {
                app.focus_transcript();
            }
            true
        })),
        ("in the chat", Box::new(|_, _window, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press_with(&[Key::Control], "b");
            true
        })),
        ("hidden", Box::new(|_, window, elapsed| {
            if window.get_sidebar_visible() || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "Ctrl+B hides the sidebar");
            check(report().transcript_focused && !report().composer_focused, "and the keyboard stays in the chat, not the composer");
            headless::press_with(&[Key::Control], "b");
            true
        })),
        ("shown", Box::new(|_, window, _| {
            if !window.get_sidebar_visible() {
                return false;
            }
            check(true, "and shows it again");
            true
        })),
        // Saved Hosts: the one that answered is kept and marked, another one
        // is found in the switcher by name, and Remove leaves it out.
        ("host saved", Box::new(|app, window, _| {
            let current = clarp_core::settings::normalized_base_url(&base());
            if !window.global::<crate::ConnectionBridge>().get_saved_hosts().iter().any(|r| r.url == current.as_str() && r.current) {
                return false;
            }
            check(true, "the Host that answered is saved and marked as the one in use");
            clarp_core::hosts::remember(app.engine.borrow_mut().settings_mut(), "http://127.0.0.1:9", "Elsewhere");
            headless::press_with(&[Key::Control], "k");
            headless::type_text("elsewhere");
            true
        })),
        ("host in the switcher", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || window.get_switcher_query() != "elsewhere" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let rows: Vec<String> = window.get_switcher_rows().iter().map(|r| format!("{}|{}|{}", r.kind, r.label, r.detail)).collect();
            check(rows.first().is_some_and(|r| r == "host|Switch to Elsewhere|http://127.0.0.1:9"), &format!("typing a saved Host's name finds it first: {rows:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("host removed", Box::new(|app, window, _| {
            if window.get_switcher_open() {
                return false;
            }
            window.global::<crate::ConnectionBridge>().invoke_remove_saved_host("http://127.0.0.1:9".into());
            check(!app.engine.borrow().saved_hosts().iter().any(|h| h.url == "http://127.0.0.1:9"), "Remove leaves the Host out of the saved list");
            true
        })),
        ("host gone from the page", Box::new(|_, window, _| {
            if window.global::<crate::ConnectionBridge>().get_saved_hosts().iter().any(|r| r.url == "http://127.0.0.1:9") {
                return false;
            }
            check(true, "and out of the connection page's list");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check lifecycle --out DIR`: Relaunch (profile or overview) opens the
/// Start dialog replacing the agent; it relaunches fresh, and forks a past
/// conversation of the same folder.
fn lifecycle_check(out: String) {
    use crate::StartAgent;
    let out2 = out.clone();
    let catalog = serde_json::json!({"providers": {
        "codex": {"label": "Codex", "sort_index": 1, "supports_resume": true, "supports_fork": true, "models": [{"id": "gpt-5", "label": "GPT-5"}]},
    }});
    fn created() -> Vec<serde_json::Value> {
        posts("/agents").into_iter().map(|r| r["body"].clone()).collect()
    }
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(move |app, _window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/catalog", &catalog).is_ok(), "the Host's Codex can resume and fork");
            app.engine.borrow_mut().reconnect();
            crate::pump();
            true
        })),
        ("relaunch", Box::new(|app, window, _| {
            if app.engine.borrow().connection_state() != "live" || !app.engine.borrow().backend_supports_fork("codex") {
                return false;
            }
            app.engine.borrow_mut().select("mike");
            crate::pump();
            check(crate::commands::run(&app_now(), window, "relaunch-agent"), "Relaunch runs");
            true
        })),
        ("start dialog", Box::new(move |_, window, elapsed| {
            let start = window.global::<StartAgent>();
            if window.get_overlay() != "start-agent" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(start.get_relaunch() && start.get_name() == "Mike", &format!("Relaunch opens the Start dialog for Mike: {}", start.get_name()));
            check(start.get_can_fork(), "Codex offers fork");
            start.set_workspace("/tmp".into());
            start.invoke_workspace_edited("/tmp".into());
            shot(&out2, "lifecycle-01-relaunch");
            start.invoke_start();
            true
        })),
        ("fresh", Box::new(|_, _window, _| {
            let Some(body) = created().pop() else { return false };
            check(body["replace_sid"] == "mike" && body.get("fork_session_id").is_none(), &format!("it relaunches Mike fresh, replacing the old session: {body}"));
            check(crate::commands::run(&app_now(), &crate::window().expect("window"), "relaunch-agent"), "Relaunch again");
            true
        })),
        ("fork mode", Box::new(|_, window, elapsed| {
            let start = window.global::<StartAgent>();
            if window.get_overlay() != "start-agent" || elapsed < Duration::from_millis(200) {
                return false;
            }
            start.set_workspace("/tmp".into());
            start.invoke_workspace_edited("/tmp".into());
            start.invoke_mode_chosen("fork".into());
            true
        })),
        ("past sessions", Box::new(|_, window, _| {
            let start = window.global::<StartAgent>();
            if start.get_past_sessions().row_count() == 0 {
                return false;
            }
            start.invoke_past_chosen(0);
            start.invoke_start();
            true
        })),
        ("forked", Box::new(|_, _window, _| {
            let bodies = created();
            let Some(body) = bodies.iter().find(|b| b.get("fork_session_id").is_some()) else { return false };
            check(body["fork_session_id"] == "old-1" && body["replace_sid"].as_str().is_some_and(|s| s.starts_with("mike")), &format!("fork starts from the chosen past conversation: {body}"));
            crate::commands::run(&app_now(), &crate::window().expect("window"), "relaunch-agent");
            true
        })),
        ("resume mode", Box::new(|_, window, elapsed| {
            let start = window.global::<StartAgent>();
            if window.get_overlay() != "start-agent" || elapsed < Duration::from_millis(200) {
                return false;
            }
            start.set_workspace("/tmp".into());
            start.invoke_workspace_edited("/tmp".into());
            start.invoke_mode_chosen("resume".into());
            true
        })),
        ("resume past", Box::new(|_, window, _| {
            let start = window.global::<StartAgent>();
            if start.get_past_sessions().row_count() == 0 {
                return false;
            }
            start.invoke_past_chosen(0);
            start.invoke_start();
            true
        })),
        ("resumed", Box::new(|_, _window, _| {
            let Some(body) = created().into_iter().find(|b| b.get("resume_session_id").is_some()) else { return false };
            check(body["resume_session_id"] == "old-1", &format!("resume reopens the chosen past conversation: {body}"));
            true
        })),
    ];
    run_stages(stages);
}

/// `--check narration --out DIR`: with plain-English tools on, an open tool
/// call shows the Host's explanation in place of the raw call.
fn narration_check(out: String) {
    let out2 = out.clone();
    let turns = serde_json::json!({"session": "rachel", "turns": [
        {"id": "n1", "role": "user", "text": "List the files"},
        {"id": "n2", "role": "assistant", "text": "Here they are.",
         "tools": [{"id": "call-1", "name": "Bash", "summary": "ls the project", "command": "ls", "status": "completed"}]},
    ]});
    let stages: Vec<Stage> = vec![
        ("live", Box::new(move |app, window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/turns", &turns).is_ok(), "the Host has a reply with a tool call");
            check(crate::commands::run(&app_now(), window, "tool-narration"), "plain-English tools switch on");
            check(crate::commands::run(&app_now(), window, "setting:detail:3"), "at Plain English");
            true
        })),
        ("folded", Box::new(|_, window, _| {
            let Some(row) = rows(window).into_iter().find(|r| r.id == "n2") else { return false };
            window.invoke_toggle_activity(app_now().active_id(), row.id, row.group_id);
            true
        })),
        ("explained", Box::new(move |app, window, _| {
            let Some(row) = rows(window).into_iter().find(|r| r.id == "n2" && r.expanded) else { return false };
            let Some(tool) = row.tools.row_data(0) else { return false };
            if tool.explanation.is_empty() {
                return false;
            }
            check(tool.narrated && tool.explanation == "Explained: ls the project", &format!("the call is explained in plain English: {:?}", tool.explanation));
            check(app.engine.borrow().settings().integer("experiments/toolDetailLevel", 0) == 3, "the level is kept");
            shot(&out2, "narration-01");
            // A message's copy button puts its text on the clipboard.
            window.invoke_copy_message(app_now().active_id(), "n2".into());
            let copied = std::env::var_os("CLARP_TEST_CLIPBOARD").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
            check(copied == "Here they are.", &format!("the copy button copies the message: {copied:?}"));
            true
        })),
    ];
    run_stages(stages);
}

/// `--check select-text --out DIR`: a message's select icon opens it as
/// plain text, Escape closes that, the command shows the whole chat under
/// who wrote each message, and Copy all copies it.
fn select_text_check(out: String) {
    let turns = serde_json::json!({"session": "rachel", "turns": [
        {"id": "s1", "role": "user", "text": "Show me the plan"},
        {"id": "s2", "role": "assistant", "text": "Step one, then step two."},
    ]});
    let stages: Vec<Stage> = vec![
        ("live", Box::new(move |app, _window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/turns", &turns).is_ok(), "the Host has a short chat");
            true
        })),
        ("loaded", Box::new(|_, window, _| {
            if !rows(window).iter().any(|r| r.id == "s2") {
                return false;
            }
            window.invoke_select_message(app_now().active_id(), "s2".into());
            true
        })),
        ("message", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "select-text" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let body = window.global::<crate::DialogsBridge>().get_select_body().to_string();
            check(body.contains("Show me the plan") && body.contains("Step one, then step two."), &format!("a message's select icon opens the whole chat, so a selection can reach the others: {body:?}"));
            let (from, to) = (window.global::<crate::DialogsBridge>().get_select_from() as usize, window.global::<crate::DialogsBridge>().get_select_to() as usize);
            check(body.get(from..to) == Some("Step one, then step two."), &format!("with that message selected: {:?}", body.get(from..to)));
            check(window.global::<crate::DialogsBridge>().get_select_title().starts_with("Select text"), "under a Select text title");
            shot(&out, "select-text-01");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("closed", Box::new(|_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(true, "Escape closes it");
            check(crate::commands::run(&app_now(), window, "select-text"), "the Select text command runs");
            true
        })),
        ("whole chat", Box::new(|_, window, _| {
            if window.get_overlay() != "select-text" {
                return false;
            }
            let body = window.global::<crate::DialogsBridge>().get_select_body().to_string();
            check(body.contains("You:\nShow me the plan") && body.contains("Step one, then step two."), &format!("the whole chat, each message under who wrote it: {body:?}"));
            check(window.global::<crate::DialogsBridge>().get_select_from() as usize == body.len() && window.global::<crate::DialogsBridge>().get_select_to() as usize == body.len(), "the caret at the latest, nothing selected");
            window.global::<crate::DialogsBridge>().invoke_select_copy_all();
            let copied = std::env::var_os("CLARP_TEST_CLIPBOARD").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
            check(copied == body, &format!("Copy all copies all of it: {copied:?}"));
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("done", Box::new(|_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(true, "and Escape closes the whole-chat page too");
            true
        })),
    ];
    run_stages(stages);
}

thread_local! {
    static PREVIEW_FROM: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static FROZEN_ORDER: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `--check sidebar --out DIR`: search and the Unread scope filter the
/// chats, finished helpers fold under their parent, an archived agent is
/// restored, and the pane header says what the agent runs. A working
/// agent's row shows its turn's running time instead of the last message's
/// time, ticking, and the last message's time again once idle (#354).
/// With the pointer over the list an older chat's news updates its row in
/// place, and the chat moves to the top once the pointer leaves (#826).
fn sidebar_check(out: String) {
    use slint::platform::Key;
    let out1 = out.clone();
    let out2 = out.clone();
    let out3 = out.clone();
    let out4 = out.clone();
    let out5 = out.clone();
    let out6 = out.clone();
    let out7 = out.clone();
    let out8 = out.clone();
    let (out9, out10, out11) = (out.clone(), out.clone(), out.clone());
    // `session` gets activity newer than every chat in `order`.
    fn news(app: &crate::App, order: &[String], session: &str, text: &str) {
        let newest = order.iter().filter_map(|s| app.engine.borrow().roster().find(s).map(|a| a.last_activity)).max().unwrap_or(0);
        let news = serde_json::json!({"session": session, "set": {"last_activity": newest + 1000, "last_message": text}});
        check(control("/__control/agent", &news).is_ok(), &format!("{session} gets newer activity than the chat above it"));
    }
    fn previewing(window: &crate::AppWindow, session: &str, text: &str) -> bool {
        window.get_chats().iter().any(|r| r.session == session && r.preview.contains(text))
    }
    fn names(window: &crate::AppWindow) -> Vec<String> {
        window.get_chats().iter().map(|r| r.name.to_string()).collect()
    }
    fn sessions(window: &crate::AppWindow) -> Vec<String> {
        window.get_chats().iter().map(|r| r.session.to_string()).collect()
    }
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|app, window, _| {
            if app.engine.borrow().conversation("rachel").is_none_or(|c| c.rows().is_empty()) || names(window).len() != 2 {
                return false;
            }
            // The agent-to-agent rooms' row counts the rooms, never a 0
            // above the chats (#846).
            let rooms = {
                use i_slint_backend_testing::ElementQuery;
                ElementQuery::from_root(window).match_predicate(|e| e.accessible_id().is_some_and(|a| a == "list-rooms")).find_first().and_then(|e| e.accessible_label()).map(|l| l.to_string()).unwrap_or_default()
            };
            check(window.get_rooms().row_count() > 0 || rooms == "Agent conversations, none yet", &format!("with no agent conversations their row shows no 0: {rooms:?}"));
            // Mike's turn started 65 s ago by the Host's clock.
            let started = chrono::Utc::now().timestamp_millis() - 65_000;
            let busy = serde_json::json!({"session": "mike", "set": {"busy": true, "latest_state": "thinking", "status_text": "Thinking", "turn_started_at": started}});
            check(control("/__control/agent", &busy).is_ok(), "Mike starts a turn");
            true
        })),
        ("turn timer", Box::new(move |_, window, _| {
            let Some(mike) = window.get_chats().iter().find(|r| r.session == "mike") else { return false };
            let stamp = mike.stamp.to_string();
            // "working 1m 05s": the row says it is a running time.
            let Some(time) = stamp.strip_prefix("working ").filter(|t| t.starts_with("1m ")) else { return false };
            if !mike.busy {
                return false;
            }
            let shape = time.len() == 6 && time.ends_with('s') && time[3..5].chars().all(|c| c.is_ascii_digit());
            check(shape, &format!("a working row shows its turn's running time where the last message's time was: {stamp}"));
            check(mike.activity == "Thinking", &format!("the status text stays as it is: {}", mike.activity));
            TURN_STAMP.with(|t| *t.borrow_mut() = stamp);
            shot(&out1, "sidebar-00-turn-timer");
            true
        })),
        ("turn ticks", Box::new(|_, window, elapsed| {
            let Some(mike) = window.get_chats().iter().find(|r| r.session == "mike") else { return false };
            let first = TURN_STAMP.with(|t| t.borrow().clone());
            if mike.stamp == first.as_str() && elapsed < Duration::from_secs(4) {
                return false;
            }
            check(mike.stamp != first.as_str(), &format!("the timer ticks by itself: {first} then {}", mike.stamp));
            let idle = serde_json::json!({"session": "mike", "set": {"busy": false, "latest_state": "idle", "status_text": "", "turn_started_at": 0}});
            check(control("/__control/agent", &idle).is_ok(), "Mike's turn ends");
            true
        })),
        ("turn over", Box::new(|app, window, _| {
            let Some(mike) = window.get_chats().iter().find(|r| r.session == "mike") else { return false };
            if mike.busy {
                return false;
            }
            let last = app.engine.borrow().roster().find("mike").map_or(0, |a| a.last_activity);
            let expected = crate::view::stamp(last);
            check(mike.stamp == expected.as_str(), &format!("idle again, the row shows the last message's time: {} (expected {expected})", mike.stamp));
            window.invoke_focus_search();
            true
        })),
        ("search", Box::new(|_, window, _| {
            if !window.get_search_focused() {
                return false;
            }
            headless::type_text("mik");
            true
        })),
        ("filtered", Box::new(|_, window, _| {
            if names(window) != ["Mike"] {
                return false;
            }
            check(window.get_keyboard_mode() == "SEARCH", "typing in the search filters the chats to Mike");
            for _ in 0..3 {
                headless::press(Key::Backspace);
            }
            true
        })),
        ("cleared", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            let event = serde_json::json!({"type": "user-notification", "session": "mike", "persona": "Mike", "preview": "news"});
            check(control("/__control/event", &event).is_ok(), "Mike has news");
            true
        })),
        ("unread", Box::new(|_, window, _| {
            if !window.get_chats().iter().any(|r| r.session == "mike" && r.unread) {
                return false;
            }
            window.invoke_choose_scope("unread".into());
            true
        })),
        ("unread only", Box::new(|_, window, _| {
            if names(window) != ["Mike"] {
                return false;
            }
            check(true, "Unread shows only the chats with news");
            window.invoke_choose_scope("all".into());
            let helper = serde_json::json!({"session": "mike", "set": {"role": "helper", "parent_agent_id": "a1", "helper_state": "working"}});
            check(control("/__control/agent", &helper).is_ok(), "Mike becomes Rachel's sub-agent");
            true
        })),
        ("sub-agent folded", Box::new(|_, window, _| {
            let Some(rachel) = window.get_chats().iter().find(|r| r.session == "rachel") else { return false };
            if rachel.fold_count != 1 || names(window) != ["Rachel"] {
                return false;
            }
            check(rachel.folded, "a sub-agent starts folded under its chat (\"1 sub-agent\")");
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "focus-sidebar");
            }
            window.set_sidebar_cursor("rachel".into());
            headless::press("l");
            true
        })),
        ("sub-agent unfolded", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            check(true, "L on the chat unfolds its sub-agent");
            window.set_sidebar_cursor("mike".into());
            headless::press(Key::LeftArrow);
            true
        })),
        ("folded from the sub-agent", Box::new(|_, window, _| {
            if names(window) != ["Rachel"] {
                return false;
            }
            check(window.get_sidebar_cursor() == "rachel", "Left on a sub-agent folds its chat and moves the cursor up to it");
            headless::press(Key::RightArrow);
            let done = serde_json::json!({"session": "mike", "set": {"helper_state": "done"}});
            check(control("/__control/agent", &done).is_ok(), "Mike finishes");
            true
        })),
        ("folded", Box::new(move |_, window, _| {
            let Some(rachel) = window.get_chats().iter().find(|r| r.session == "rachel") else { return false };
            if rachel.done_count != 1 || names(window) != ["Rachel"] {
                return false;
            }
            check(!rachel.done_expanded, "a finished helper folds under its parent as \"1 helper done\"");
            shot(&out2, "sidebar-01-helpers");
            window.invoke_done_helpers_toggled(rachel.done_parent);
            true
        })),
        ("unfolded", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            check(true, "the line unfolds the helper");
            let back = serde_json::json!({"session": "mike", "set": {"role": "agent", "parent_agent_id": "", "helper_state": "", "archived_at": 1790000000}});
            check(control("/__control/agent", &back).is_ok(), "Mike is archived");
            true
        })),
        ("archived", Box::new(|_, window, _| {
            if window.get_archived().row_count() != 1 || names(window) != ["Rachel"] {
                return false;
            }
            window.invoke_show_archive(true);
            let row = window.get_archived().row_data(0).expect("archived row");
            check(row.archived && row.name == "Mike", "an archived agent leaves the chats for the archive");
            window.invoke_restore_agent(row.session);
            true
        })),
        ("restored", Box::new(|_, window, _| {
            if window.get_archived().row_count() != 0 || names(window).len() != 2 {
                return false;
            }
            check(posts("/agent-archive").last().is_some_and(|r| r["body"]["archived"] == false), "Restore brings it back");
            window.invoke_show_archive(false);
            let runtime = serde_json::json!({"session": "rachel", "set": {"model": "", "effort": "", "status_text": "Reading the docs"}});
            check(control("/__control/agent", &runtime).is_ok(), "Rachel reports a status and no model");
            true
        })),
        ("header", Box::new(|_, window, _| {
            let pane = view();
            if pane.status != "Reading the docs" {
                return false;
            }
            check(pane.model.is_empty() && pane.effort.is_empty(), "the header then says the model is not reported and the effort is the default");
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "toggle-compact");
            }
            true
        })),
        ("compact", Box::new(move |_, window, elapsed| {
            if !window.get_explorer_compact() || elapsed < Duration::from_millis(300) {
                return false;
            }
            let width = window.get_explorer_compact_width();
            check(width < 320.0 && width >= 120.0, &format!("the compact explorer narrows to an average row: {width}px"));
            check(compact_marks().is_empty(), "nothing runs, so no compact row shows a work mark");
            WIDTH_BEFORE.with(|w| w.set(width));
            QUEUED_BEFORE.with(|q| q.set(window.get_chats().iter().any(|c| c.queue > 0)));
            shot(&out3, "sidebar-02-compact");
            // Rachel runs Mike as a helper (its mirror job too) and two processes.
            let helper = serde_json::json!({"session": "mike", "set": {"role": "helper", "parent_agent_id": "a1", "helper_state": "working"}});
            let job = |id: &str, kind: &str, title: &str| serde_json::json!({"job_id": id, "agent_id": "a1", "session": "rachel", "status": "running", "kind": kind, "title": title});
            let jobs = serde_json::json!({"jobs": [job("w1", "watch", "Watch the build"), job("w2", "watch", "Tail the logs"), job("h1", "sub-agent", "Mike")],
                "event": {"type": "background-job-updated", "job": job("w1", "watch", "Watch the build")}});
            let sent = control("/__control/agent", &helper).and_then(|()| control("/__control/jobs", &jobs));
            check(sent.is_ok(), &format!("Rachel starts a helper and two processes: {sent:?}"));
            true
        })),
        ("compact marks", Box::new(|_, window, elapsed| {
            let marks = compact_marks();
            let kinds: Vec<(&str, &str)> = marks.iter().map(|m| (m.0.as_str(), m.1.as_str())).collect();
            if kinds != [("compact-helpers", "1"), ("compact-processes", "2")] || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(true, "Rachel's compact row marks one running helper and two processes, each with its own icon and count");
            let row = explorer_row("Rachel").unwrap_or_default();
            let inside = |m: &Rect| m.0 >= row.0 && m.0 + m.2 <= row.0 + row.2 && m.1 >= row.1 && m.1 + m.3 <= row.1 + row.3;
            check(row.3 <= 40.0 && marks.iter().all(|m| inside(&m.2)), &format!("the marks fit inside the compact row {row:?}: {marks:?}"));
            // A helper leaves the Ctrl+J queue, which can take the last queue
            // number (and its badge) out of the compact width; the work marks
            // themselves add nothing.
            let queued = window.get_chats().iter().any(|c| c.queue > 0);
            let badge = (queued as i32 - QUEUED_BEFORE.with(Cell::get) as i32) as f32 * 22.0;
            let width = window.get_explorer_compact_width();
            check(width == width_before() + badge, &format!("the marks leave the compact explorer's width as it was: {width}px, before {}px, queue badge {badge:+}px", width_before()));
            let turning = spinners(true);
            check(turning.iter().any(|s| within(s, &marks[1].2)), &format!("the processes mark is a turning spinner, not an hourglass: {turning:?} in {:?}", marks[1].2));
            check(!turning.iter().chain(spinners(false).iter()).any(|s| within(s, &marks[0].2)), "the helpers mark keeps the agent glyph");
            let processes = marks[1].2;
            click_at(window, processes.0 + processes.2 / 2.0, processes.1 + processes.3 / 2.0);
            let titles: Vec<String> = window.global::<crate::ProcessesBridge>().get_jobs().iter().map(|j| j.title.to_string()).collect();
            check(window.get_overlay() == "processes" && titles.iter().any(|t| t == "Watch the build"),
                &format!("clicking a compact mark opens the process popover, as the full row's does: {titles:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("compact popover closed", Box::new(|_, window, _| {
            window.get_overlay().is_empty()
        })),
        ("compact marks shot", Box::new(move |app, _, elapsed| {
            // Fonts and the theme settle before each shot.
            let theme = app.engine.borrow().reading_theme();
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            match theme.as_str() {
                "paper" => {
                    check(!spinners(true).is_empty(), "the spinner turns in the light theme");
                    shot(&out5, "sidebar-02b-compact-work-light");
                    app.engine.borrow_mut().set_reading_theme("night");
                    crate::pump();
                    false
                }
                "night" if elapsed > Duration::from_millis(1200) => {
                    shot(&out5, "sidebar-02c-compact-work-dark");
                    check(compact_marks().len() == 2, "the marks stay in the light and the dark theme");
                    check(!spinners(true).is_empty(), "and the spinner turns in the dark theme too");
                    let done = serde_json::json!({"session": "mike", "set": {"helper_state": "done"}});
                    let sent = control("/__control/agent", &done).and_then(|()| control("/__control/jobs", &serde_json::json!({"jobs": [],
                        "event": {"type": "background-job-updated", "job": {"job_id": "w1", "agent_id": "a1", "status": "completed"}}})));
                    check(sent.is_ok(), &format!("the helper and the processes finish: {sent:?}"));
                    true
                }
                "night" => false,
                _ => {
                    THEME_BEFORE.with(|t| *t.borrow_mut() = theme);
                    app.engine.borrow_mut().set_reading_theme("paper");
                    crate::pump();
                    false
                }
            }
        })),
        ("compact marks gone", Box::new(|app, _, _| {
            if !compact_marks().is_empty() {
                return false;
            }
            check(true, "the marks go when the helper and the processes finish, though the finished helper stays listed under its open \"helpers done\" line");
            check(spinners(true).is_empty() && spinners(false).is_empty(), "and no spinner is left turning or standing once the processes finish");
            let back = serde_json::json!({"session": "mike", "set": {"role": "agent", "parent_agent_id": "", "helper_state": ""}});
            check(control("/__control/agent", &back).is_ok(), "Mike is a chat again");
            let theme = THEME_BEFORE.with(|t| t.borrow().clone());
            app.engine.borrow_mut().set_reading_theme(&theme);
            crate::pump();
            true
        })),
        ("compact rows back", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            window.invoke_focus_search();
            true
        })),
        ("compact search", Box::new(move |_, window, elapsed| {
            if !window.get_search_focused() || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(true, "/ opens the search in the compact explorer");
            shot(&out4, "sidebar-03-compact-search");
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "focus-sidebar");
                crate::commands::run(&app, window, "toggle-preview");
            }
            true
        })),
        ("preview on", Box::new(|app, window, _| {
            if !window.get_sidebar_focused() {
                return false;
            }
            let before = app.engine.borrow().selected_session().to_owned();
            headless::press(if window.get_sidebar_cursor() == "mike" { "k" } else { "j" });
            PREVIEW_FROM.with(|p| *p.borrow_mut() = before);
            true
        })),
        ("previewed", Box::new(|app, window, elapsed| {
            let before = PREVIEW_FROM.with(|p| p.borrow().clone());
            if app.engine.borrow().selected_session() == before || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(window.get_sidebar_focused() && !report().composer_focused, "live preview opens the chat under the cursor and leaves the keyboard in the explorer");
            true
        })),
        ("pointer moves over the list", Box::new(|app, window, _| {
            let names = names(window);
            let (Some(top), true) = (names.first(), names.len() == 2) else { return false };
            let Some(row) = explorer_row(top) else { return false };
            // The pointer alone holds the list: the keyboard goes to the composer.
            app.focus_composer();
            headless::pointer_move(row.0 + row.2 / 2.0, row.1 + row.3 / 2.0);
            FROZEN_ORDER.with(|o| *o.borrow_mut() = sessions(window));
            true
        })),
        ("pointer over the list", Box::new(|app, window, _| {
            if !window.get_sidebar_pointer_in_list() || window.get_sidebar_focused() {
                return false;
            }
            check(app.list_frozen.get(), "the pointer over the list holds its order");
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            news(app, &order, &order[1], "Fresh news while you look");
            true
        })),
        ("frozen", Box::new(move |_, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if !previewing(window, &order[1], "Fresh news while you look") || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(sessions(window) == order, &format!("while the pointer is over the list no row moves: {:?}, was {order:?}", sessions(window)));
            check(true, "and the lower row shows its new preview in place");
            shot(&out6, "sidebar-04-frozen-under-pointer");
            // Out of the list, over the chat.
            let (width, height, scale) = headless::size_from_env();
            headless::pointer_move(width as f32 / scale - 60.0, height as f32 / scale / 2.0);
            true
        })),
        ("caught up", Box::new(move |app, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if window.get_sidebar_pointer_in_list() || sessions(window).first() != Some(&order[1]) || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(!app.list_frozen.get(), "the pointer leaving the list lets its order go");
            check(sessions(window) == [order[1].clone(), order[0].clone()], &format!("and the chat with news moves to the top in one update: {:?}", sessions(window)));
            shot(&out7, "sidebar-05-caught-up");
            // Now the keyboard alone: J/K in the list, the pointer over the chat.
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "focus-sidebar");
            }
            true
        })),
        ("keyboard in the list", Box::new(|app, window, _| {
            if !window.get_sidebar_focused() || window.get_sidebar_pointer_in_list() {
                return false;
            }
            check(app.list_frozen.get(), "the keyboard in the list holds its order too");
            let order = sessions(window);
            window.set_sidebar_cursor(order[0].clone().into());
            FROZEN_ORDER.with(|o| *o.borrow_mut() = order.clone());
            news(app, &order, &order[1], "News while you step through");
            true
        })),
        ("frozen under the keyboard", Box::new(|_, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if !previewing(window, &order[1], "News while you step through") || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(sessions(window) == order, &format!("while the list has the keyboard no row moves: {:?}, was {order:?}", sessions(window)));
            headless::press("j");
            true
        })),
        ("j in the held list", Box::new(move |app, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if window.get_sidebar_cursor() != order[1].as_str() || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(sessions(window) == order, "J steps to the next row as shown, and the list still holds");
            shot(&out8, "sidebar-06-frozen-under-keyboard");
            // The composer taking the keyboard counts as leaving the list.
            app.focus_composer();
            true
        })),
        ("caught up after the keyboard", Box::new(|app, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if window.get_sidebar_focused() || sessions(window).first() != Some(&order[1]) || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(!app.list_frozen.get(), "the composer taking the keyboard lets the order go");
            check(sessions(window) == [order[1].clone(), order[0].clone()], &format!("and the list catches up in one update: {:?}", sessions(window)));
            // Triage: Rachel works, Mike waits for an answer.
            let set = control("/__control/agent", &serde_json::json!({"session": "rachel", "set": {"latest_state": "thinking", "busy": true}}))
                .and_then(|()| control("/__control/agent", &serde_json::json!({"session": "mike", "set": {"latest_state": "waiting", "busy": false, "last_message": "Which region?"}})));
            check(set.is_ok(), &format!("Rachel works and Mike waits for an answer: {set:?}"));
            true
        })),
        ("triage counts", Box::new(|_, window, elapsed| {
            if window.get_triage_working() < 1 || window.get_triage_needs() < 1 {
                check(elapsed < Duration::from_secs(5), &format!("the chips count who works ({}) and who needs you ({})", window.get_triage_working(), window.get_triage_needs()));
                return elapsed >= Duration::from_secs(5);
            }
            run_command(window, "list-working");
            true
        })),
        ("working", Box::new(move |_, window, elapsed| {
            let shown = sessions(window);
            if window.get_scope() != "working" || shown.contains(&"mike".to_owned()) || elapsed < Duration::from_millis(300) {
                check(elapsed < Duration::from_secs(5), &format!("Working lists the working chats only: {shown:?}"));
                return elapsed >= Duration::from_secs(5);
            }
            check(shown.contains(&"rachel".to_owned()), &format!("Rachel, at work, is in Working: {shown:?}"));
            shot(&out9, "sidebar-07-working");
            run_command(window, "list-needs-you");
            true
        })),
        ("needs you", Box::new(move |_, window, elapsed| {
            let shown = sessions(window);
            if window.get_scope() != "needs-you" || !shown.contains(&"mike".to_owned()) || elapsed < Duration::from_millis(300) {
                check(elapsed < Duration::from_secs(5), &format!("Needs you lists Mike, who waits for an answer: {shown:?}"));
                return elapsed >= Duration::from_secs(5);
            }
            check(!shown.contains(&"rachel".to_owned()), &format!("and not Rachel, who works: {shown:?}"));
            shot(&out10, "sidebar-08-needs-you");
            // S on Mike's row in the explorer snoozes him until his next message.
            run_command(window, "focus-sidebar");
            window.set_sidebar_cursor("mike".into());
            true
        })),
        ("snooze key", Box::new(|_, window, elapsed| {
            if !window.get_sidebar_focused() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press("s");
            true
        })),
        ("snoozed", Box::new(move |app, window, elapsed| {
            let shown = sessions(window);
            if shown.contains(&"mike".to_owned()) || window.get_triage_snoozed() != 1 {
                check(elapsed < Duration::from_secs(5), &format!("S snoozes Mike: out of Needs you ({shown:?}), one snoozed ({})", window.get_triage_snoozed()));
                return elapsed >= Duration::from_secs(5);
            }
            check(app.engine.borrow().settings().get(crate::triage::SETTING).and_then(|v| v.get("mike")).is_some(), "the snooze is kept on this device");
            run_command(window, "list-snoozed");
            true
        })),
        ("snoozed list", Box::new(move |_, window, elapsed| {
            let mike = window.get_chats().iter().find(|r| r.session == "mike");
            if window.get_scope() != "snoozed" || mike.is_none() || elapsed < Duration::from_millis(300) {
                check(elapsed < Duration::from_secs(5), "Snoozed lists Mike");
                return elapsed >= Duration::from_secs(5);
            }
            check(mike.is_some_and(|r| r.snoozed == "next message"), "his row says until when: his next message");
            shot(&out11, "sidebar-09-snoozed");
            run_command(window, "list-needs-you");
            // Mike writes again: the snooze ends.
            let set = control("/__control/agent", &serde_json::json!({"session": "mike", "set": {"last_message": "Never mind, I picked one."}}));
            check(set.is_ok(), "Mike writes a new message");
            true
        })),
        ("woken", Box::new(|_, window, elapsed| {
            let shown = sessions(window);
            if !shown.contains(&"mike".to_owned()) || window.get_triage_snoozed() != 0 {
                check(elapsed < Duration::from_secs(5), &format!("his next message wakes Mike: back in Needs you ({shown:?})"));
                return elapsed >= Duration::from_secs(5);
            }
            check(true, "a new message ends a snooze until the next message");
            run_command(window, "list-all");
            true
        })),
    ];
    run_stages(stages);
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

fn transcript_check(out: String) {
    {
    let tools = serde_json::json!({"session": "rachel", "turns": [
        {"id": "t1", "role": "user", "text": "Run the build"},
        {"id": "t2", "role": "assistant", "text": "", "activity_count": 2, "tool_details_available": true},
        {"id": "t3", "role": "assistant", "text": "", "activity_count": 1, "tool_details_available": true},
        {"id": "t4", "role": "assistant", "text": "I read **main.rs**.",
         "tools": [{"name": "Read", "file_path": "src/main.rs", "status": "completed", "result": "fn main() {}"},
                   {"name": "Bash", "command": "sleep 60", "status": "failed", "result": "<tool_use_error>Blocked: standalone sleep 60.</tool_use_error>"}]},
        {"id": "t5", "role": "assistant", "text": "Done."},
        // A reply with a spoken gist, and one that is only spoken (#823).
        {"id": "t6", "role": "assistant", "text": "<speak>Sure, the gist: <vox>um,</vox> the build is green.</speak>\n## Build report\n\nAll **42** tests pass."},
        {"id": "t7", "role": "assistant", "text": "<speak>Anything else?</speak>"},
    ]});
    let fill = |count: usize| serde_json::json!({"session": "mike", "count": count, "prefix": "Line"});
    let out_spoken = out.clone();
    let out2 = out.clone();
    let out3 = out.clone();
    let out_wide = out.clone();
    let out_wide_start = out.clone();
    let offset = Rc::new(Cell::new(0.0f32));
    let offset2 = offset.clone();
    let stages: Vec<Stage> = vec![
        ("live", Box::new(move |app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/turns", &tools).is_ok(), "the Host takes a transcript with tool calls");
            app.engine.borrow_mut().select("rachel");
            crate::pump();
            true
        })),
        ("spoken summary", Box::new(move |_, window, elapsed| {
            let rows = rows(window);
            let (Some(gist), Some(only)) = (rows.iter().find(|r| r.id == "t6"), rows.iter().find(|r| r.id == "t7")) else { return false };
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            let first = gist.blocks.row_data(0);
            check(gist.spoken == "Sure, the gist: the build is green.", &format!("a reply's spoken part is its summary line, fillers out: {:?}", gist.spoken));
            check(
                first.as_ref().is_some_and(|b| b.kind == "heading") && gist.blocks.iter().all(|b| !format!("{:?}", b.styled).contains("gist")),
                "the written part is the reply's Markdown, opening with its heading, without the gist",
            );
            check(spoken_drawn("spoken:t6"), "the summary line is drawn");
            let words: Vec<String> = only.blocks.iter().map(|b| format!("{:?}", b.styled)).collect();
            check(
                only.spoken.is_empty() && only.blocks.row_count() == 1 && words[0].contains("Anything else?"),
                &format!("a reply that is only spoken shows its words once, as its text: {:?} / {words:?}", only.spoken),
            );
            check(!spoken_drawn("spoken:t7"), "a spoken-only reply draws no summary line");
            shot(&out_spoken, "transcript-00-spoken-summary");
            true
        })),
        ("tool rows fold", Box::new(|_, window, _| {
            let rows = rows(window);
            let Some(group) = rows.iter().find(|r| !r.group_id.is_empty()) else { return false };
            check(group.activity_label.starts_with("3 tool calls"), &format!("old activity folds into one row: {:?}", group.activity_label));
            check(!group.expanded && group.tools.row_count() == 0, "a folded group shows no tool cards");
            let read = rows.iter().find(|r| r.id == "t4");
            check(read.is_some_and(|r| r.activity_label == "2 tool calls" && !r.expanded), "a reply's own tool calls are folded behind its toggle");
            window.invoke_toggle_activity(app_now().active_id(), group.id.clone(), group.group_id.clone());
            window.invoke_toggle_activity(app_now().active_id(), "t4".into(), "".into());
            true
        })),
        ("tools open with details", Box::new(move |_, window, _| {
            let rows = rows(window);
            let Some(group) = rows.iter().find(|r| !r.group_id.is_empty()) else { return false };
            if !group.expanded || group.tools.row_count() < 2 {
                return false;
            }
            let names: Vec<String> = group.tools.iter().map(|t| t.name.to_string()).collect();
            check(names.iter().all(|n| n == "Bash"), &format!("opening a group fetches the tool calls the Host left out: {names:?}"));
            let read = rows.iter().find(|r| r.id == "t4").expect("t4");
            let tool = read.tools.row_data(0);
            check(
                read.expanded && tool.as_ref().is_some_and(|t| t.name == "Read" && t.summary == "src/main.rs" && t.detail.contains("fn main")),
                "a reply's tool card shows name, file and result",
            );
            // A refused tool says why in plain words, without the runtime's tags.
            let refused = read.tools.row_data(1).map(|t| t.detail.to_string()).unwrap_or_default();
            check(refused.contains("Blocked: standalone sleep 60.") && !refused.contains("tool_use_error"), &format!("a refused tool's reason shows without its tags: {refused:?}"));
            shot(&out2, "transcript-01-tools");
            true
        })),
        ("folds again", Box::new(move |app, window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            let rows_now = rows(window);
            let group = rows_now.iter().find(|r| !r.group_id.is_empty()).expect("group");
            window.invoke_toggle_activity(app_now().active_id(), group.id.clone(), group.group_id.clone());
            let folded = rows(window).iter().find(|r| !r.group_id.is_empty()).is_some_and(|r| !r.expanded);
            check(folded, "a second toggle folds the group");
            check(control("/__control/fill", &fill(80)).is_ok(), "the Host takes a long chat");
            app.engine.borrow_mut().select("mike");
            crate::pump();
            true
        })),
        ("long chat follows", Box::new(|_, window, elapsed| {
            if rows(window).len() < 80 || elapsed < Duration::from_millis(600) {
                return false;
            }
            check(report().follows && report().at_end, &format!("a chat opens at its latest message (follows {}, at end {}, offset {})", report().follows, report().at_end, report().offset));
            app_now().focus_transcript();
            true
        })),
        ("transcript keyboard", Box::new(|_, _window, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::PageUp);
            headless::press(slint::platform::Key::PageUp);
            true
        })),
        ("paused", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(report().transcript_focused, "Escape-style focus gives the transcript the keyboard");
            check(!report().follows && !report().at_end, "Page Up scrolls back and stops following");
            offset.set(report().offset);
            check(control("/__control/fill", &fill(90)).is_ok(), "the Host adds rows");
            true
        })),
        ("stays put", Box::new(move |_, window, elapsed| {
            if rows(window).len() < 90 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(!report().follows, "new rows do not pull a reader who scrolled up");
            let moved = (report().offset - offset2.get()).abs();
            check(moved < 1.0, &format!("the reader's place holds ({moved}px)"));
            // Up to the top, then back down by paging alone (no End).
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("at the top", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            for _ in 0..80 {
                headless::press(slint::platform::Key::PageDown);
            }
            true
        })),
        ("paged down", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            check(report().at_end, &format!("paging down from the top reaches the latest again (offset {}, at end {})", report().offset, report().at_end));
            headless::press(slint::platform::Key::End);
            true
        })),
        ("resumes", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(report().follows && report().at_end, "End returns to the latest and follows again");
            check(control("/__control/fill", &fill(100)).is_ok(), "the Host adds more rows");
            true
        })),
        ("follows new rows", Box::new(move |_, window, elapsed| {
            if rows(window).len() < 100 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(report().at_end, "following keeps the latest in view as rows arrive");
            shot(&out3, "transcript-02-following");
            let long = serde_json::json!({"session": "long", "count": 250, "prefix": "Line"});
            check(
                control("/__control/add-agent", &serde_json::json!({"session": "long"})).is_ok() && control("/__control/fill", &long).is_ok(),
                "the Host holds a chat longer than one page",
            );
            true
        })),
        ("open the long chat", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find("long").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("long");
            crate::pump();
            true
        })),
        ("one page", Box::new(|_, window, elapsed| {
            let rows = rows(window);
            if rows.len() != 100 || rows.last().is_none_or(|r| r.id != "long-249") || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(rows[0].id == "long-150", &format!("the chat loads its latest page: first {}", rows[0].id));
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("older page", Box::new(|_, window, elapsed| {
            let rows = rows(window);
            if rows.len() < 200 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(rows[0].id == "long-50" && rows.len() == 200, &format!("reaching the top loads the page before: first {}", rows[0].id));
            check(
                !report().follows && report().offset < -1000.0,
                &format!("the reader stays on the row they were reading ({}px)", report().offset),
            );
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("oldest page", Box::new(|app, window, elapsed| {
            let rows = rows(window);
            if rows.len() < 250 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(rows[0].id == "long-0", "the next page reaches the first message");
            check(app.engine.borrow().conversation("long").is_some_and(|c| !c.has_more()), "and there is nothing older to load");
            // A settled turn whose first row holds text and a tool call, as
            // a Host with turn summaries sends it.
            let at = |s: u32| format!("2026-11-25T10:00:{s:02}Z");
            let turn = serde_json::json!({"session": "rachel", "turns": [
                {"id": "o-u1", "role": "user", "text": "Run it", "origin": "user", "trace_id": "o-t1", "timestamp": at(0)},
                {"id": "o-a1", "role": "assistant", "text": "PRELUDE: running it now.", "phase": "final", "trace_id": "o-t1", "timestamp": at(1),
                 "tools": [{"name": "Bash", "summary": "sleep 60", "status": "failed", "id": "o-c1", "command": "sleep 60", "result": "<tool_use_error>Blocked.</tool_use_error>"}]},
                {"id": "o-a2", "role": "assistant", "text": "FINALE: it was blocked.", "phase": "final", "trace_id": "o-t1", "timestamp": at(6),
                 "turn": {"turn_id": "o-t1", "status": "completed", "started_at_ms": 1_000, "ended_at_ms": 7_000, "worked_ms": 6_000, "tool_count": 1}},
                {"id": "o-u2", "role": "user", "text": "Say hi", "origin": "user", "trace_id": "o-t2", "timestamp": at(30)},
                {"id": "o-a3", "role": "assistant", "text": "Hi!", "phase": "final", "trace_id": "o-t2", "timestamp": at(31)},
            ]});
            check(control("/__control/turns", &turn).is_ok(), "the Host takes a settled turn with text and a tool in one row");
            check(control("/__control/turn-summary", &serde_json::json!({"on": true})).is_ok(), "the Host sends turn summaries");
            app.engine.borrow_mut().select("rachel");
            app.engine.borrow_mut().reconnect();
            true
        })),
        ("text before its tool", Box::new(|app, window, elapsed| {
            let ids: Vec<String> = rows(window).iter().map(|r| r.id.to_string()).collect();
            let at = |id: &str| ids.iter().position(|i| i == id);
            let tool = ids.iter().position(|i| i.contains("o-c1"));
            let ready = app.engine.borrow().log_turn_summary() && at("o-a3").is_some() && tool.is_some();
            if !ready {
                check(elapsed < Duration::from_secs(8), &format!("the settled turn is drawn with its tool row: {ids:?}"));
                return elapsed >= Duration::from_secs(8);
            }
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            // Its text came with its own tool and words followed: said along
            // the way, as live drew it (#827). Grouped folds it with the work;
            // the refused tool stays in view, then the answer.
            let fold = at("live:fold:o-t1");
            check(at("o-a1").is_none() && fold.is_some_and(|f| Some(f) < tool) && tool < at("o-a2"),
                &format!("settled, the text folds with the work as live folded it, the refused tool and then the answer stay: {ids:?}"));
            // A table wider than the chat (eight columns).
            let header = "| Agent | Host | Region | Backend | Model | Context used | Queue | Last note |";
            let rule = "|---|---|---|---|---|---|---|---|";
            let line = |i: usize| format!("| agent-{i} | build-host-{i}.example | europe-north1-a | claude-code | opus-five-five | 412K of 1M tokens | {i} waiting | finished the migration and wrote the report |");
            let table = format!("Here is the fleet:\n\n{header}\n{rule}\n{}\n{}\n{}", line(1), line(2), line(3));
            let wide = serde_json::json!({"session": "rachel", "turns": [
                {"id": "w-u", "role": "user", "text": "Show the fleet"},
                {"id": "w-a", "role": "assistant", "text": table},
            ]});
            check(control("/__control/turns", &wide).is_ok(), "the Host takes a reply with an eight-column table");
            true
        })),
        ("wide table", Box::new(move |_, window, elapsed| {
            use i_slint_backend_testing::ElementQuery;
            let shown = rows(window).iter().any(|r| r.id == "w-a");
            let find = |id: &str| {
                let id = id.to_owned();
                ElementQuery::from_root(window).match_predicate(move |e| e.accessible_id().is_some_and(|a| a == id.as_str()) && e.size().width > 0.0).find_first()
            };
            let scroll = find("table-scroll");
            if !shown || scroll.is_none() || elapsed < Duration::from_millis(500) {
                check(elapsed < Duration::from_secs(8), &format!("a table wider than the chat says it scrolls sideways (row shown {shown})"));
                return elapsed >= Duration::from_secs(8);
            }
            let chat = find(&format!("chat:{}", app_now().active_id()));
            if let (Some(chat), Some(scroll)) = (chat, scroll.as_ref()) {
                let (c, t) = (rect(&chat), rect(scroll));
                check(t.0 >= c.0 - 0.5 && t.0 + t.2 <= c.0 + c.2 + 0.5, &format!("the table stays inside the chat, its rest a scroll away: table {t:?}, chat {c:?}"));
            }
            check(scroll.as_ref().and_then(|e| e.accessible_label()).is_some_and(|l| l.starts_with("8 columns")), "it names its eight columns");
            shot(&out_wide_start, "transcript-wide-table-start");
            scroll.map(|e| e.invoke_accessible_default_action());
            true
        })),
        ("wide table end", Box::new(move |_, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            shot(&out_wide, "transcript-wide-table-end");
            true
        })),
    ];
    let _ = out;
    run_stages(stages);
    }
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

/// `--check updates --out DIR`: a running job shows in its chat's row and
/// process popover (Escape / click outside close it), Ctrl+2 opens the
/// Updates, a decision resolves, a job cancels, Ctrl+R reloads, a report
/// opens and closes, Escape and the rail switch surfaces, and Ctrl+J opens
/// the next chat that wants the user.
fn updates_check(out: String) {
    use slint::platform::Key;
    let (out1, out2, out3, out5, out6, out4) = (out.clone(), out.clone(), out.clone(), out.clone(), out.clone(), out);
    let spinner_theme: Rc<RefCell<String>> = Rc::default();
    let spinner_theme2 = spinner_theme.clone();
    let attention_gets = Rc::new(Cell::new(0usize));
    let gets = attention_gets.clone();
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            let decision = |id: &str, title: &str, question: &str, context: &str, yes: &str, no: &str, revision: i64| serde_json::json!({
                "id": id, "decision_id": id, "session": "mike", "agent_name": "Mike", "kind": "decision", "title": title,
                "question": question, "context": context, "yes_label": yes, "no_label": no, "revision": revision});
            let items = serde_json::json!({"items": [
                decision("d1", "Deploy to production?", "The release branch is green. Ship it to production now?",
                         "All 214 tests pass; the canary has run for 30 minutes.", "Deploy", "Hold", 3),
                decision("d2", "Rotate the API key?", "The staging key expires on Friday.", "", "Yes", "No", 1)]});
            let now = chrono::Utc::now().timestamp_millis();
            let job = serde_json::json!({"job_id": "j1", "agent_id": "a1", "session": "rachel", "status": "running", "kind": "watch",
                "title": "Index the docs", "detail": "12 of 48 files", "metadata": {"completed": 12, "total": 48},
                "started_at": now - 95_000, "heartbeat_at": now - 4_000, "updated_at": now});
            let jobs = serde_json::json!({"jobs": [job], "event": {"type": "background-job-updated", "job": job}});
            let sent = control("/__control/attention", &items).and_then(|()| control("/__control/jobs", &jobs));
            check(sent.is_ok(), &format!("the fake Host takes the attention items and the job: {sent:?}"));
            true
        })),
        ("job listed", Box::new(|app, window, _| {
            let row = window.get_chats().iter().find(|r| r.session == "rachel");
            if app.engine.borrow().background_jobs().len() != 1 || !row.as_ref().is_some_and(|r| r.jobs == 1) || window.get_attention() != 2 {
                return false;
            }
            check(true, "the job shows in Rachel's row and the rail counts two decisions");
            // The spinner on Rachel's row.
            let (px, py) = labelled("1 background job running")
                .map(|r| (r.0 + r.2 / 2.0, r.1 + r.3 / 2.0))
                .unwrap_or((297.0, 128.0));
            click_at(window, px, py);
            let jobs: Vec<crate::ProcessJob> = window.global::<crate::ProcessesBridge>().get_jobs().iter().collect();
            check(window.get_overlay() == "processes", "clicking the row's indicator opens the process popover");
            check(!spinners(true).is_empty(), "Rachel's row shows a turning spinner for the job");
            check(
                jobs.len() == 1 && jobs[0].title == "Index the docs" && jobs[0].detail == "watch · 12 of 48 files" && jobs[0].elapsed != "",
                &format!("it lists the job with its kind, detail and running time: {:?}", jobs.first().map(|j| (j.detail.clone(), j.elapsed.clone()))),
            );
            check(window.global::<crate::ProcessesBridge>().get_count() == "1 running", &format!("and counts it: {}", window.global::<crate::ProcessesBridge>().get_count()));
            true
        })),
        ("popover drawn", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(spinners(true).len() >= 2, &format!("the popover's job turns a spinner too: {} turning", spinners(true).len()));
            shot(&out1, "updates-01-processes");
            headless::press(Key::Escape);
            true
        })),
        ("popover closed", Box::new(|_, window, elapsed| {
            // The composer takes the keyboard back a frame after the close.
            if !window.get_overlay().is_empty() || (!report().composer_focused && elapsed < Duration::from_secs(2)) {
                return false;
            }
            check(report().composer_focused, "Escape closes the popover; the composer has the keyboard back");
            window.global::<crate::ProcessesBridge>().invoke_show("rachel".into(), 330.0, 60.0);
            click_at(window, 1100.0, 700.0);
            check(window.get_overlay().is_empty(), "a click outside closes it too");
            true
        })),
        ("chat again", Box::new(|_, _window, elapsed| {
            if !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press_with(&[Key::Control], "2");
            true
        })),
        ("open", Box::new(|app, window, elapsed| {
            let engine = app.engine.borrow();
            let updates = window.global::<crate::UpdatesBridge>();
            let loaded = !engine.updates_loading() && engine.update_artifacts().len() == 4 && updates.get_attention().row_count() == 2;
            if window.get_surface() != "updates" || !loaded || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(window.get_updates_focused() && window.get_keyboard_mode() == "UPDATES", &format!("Ctrl+2 opens the Updates with the keyboard in them ({}, {})", window.get_updates_focused(), window.get_keyboard_mode()));
            let jobs: Vec<crate::JobView> = updates.get_jobs().iter().collect();
            check(jobs.len() == 1 && jobs[0].active && (jobs[0].progress - 0.25).abs() < 0.01 && jobs[0].status == "RUNNING", "the job shows running with its progress");
            let artifacts: Vec<crate::ArtifactView> = updates.get_artifacts().iter().collect();
            check(
                artifacts.iter().filter(|a| a.readable).count() == 2 && artifacts[1].title == "Findings" && artifacts[1].kind == "DOCUMENT",
                "the artifacts list, the document and the page readable",
            );
            true
        })),
        ("spinning", Box::new(move |_, _window, elapsed| {
            if spinners(true).len() < 2 {
                return elapsed > Duration::from_secs(3) && {
                    check(false, &format!("the running job turns a spinner in the Updates and in Rachel's row: {} turning", spinners(true).len()));
                    live_checks::mark();
                    true
                };
            }
            check(true, "the running job turns a spinner in the Updates and in Rachel's row");
            live_checks::mark();
            true
        })),
        ("spinner frames", Box::new(move |app, _window, elapsed| {
            if elapsed < Duration::from_millis(1200) {
                return false;
            }
            let (fps, cpu, over) = live_checks::since_mark();
            // The shared clock turns spinners ten times a second (motion.rs).
            check(fps > live_checks::NO_SHIMMER_FPS && fps <= 13.0, &format!("the spinners turn, at most ten times a second: {fps:.0} frames/s, CPU {cpu:.0}% over {over:.1?}"));
            shot(&out5, "updates-03-spinner-terminal");
            *spinner_theme.borrow_mut() = app.engine.borrow().reading_theme();
            app.engine.borrow_mut().set_reading_theme("word");
            crate::pump();
            true
        })),
        ("spinner word", Box::new(move |app, _window, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            check(spinners(true).len() >= 2, "they turn in Word too");
            shot(&out6, "updates-04-spinner-word");
            let theme = spinner_theme2.borrow().clone();
            app.engine.borrow_mut().set_reading_theme(&theme);
            crate::pump();
            live_checks::set_reduced_motion(true);
            true
        })),
        ("spinner still", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(spinners(true).is_empty() && spinners(false).len() >= 2, &format!("Reduce Motion: the spinners stand still as a running mark ({} still)", spinners(false).len()));
            live_checks::mark();
            true
        })),
        ("still frames", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(1500) {
                return false;
            }
            let (fps, cpu, over) = live_checks::since_mark();
            check(fps <= live_checks::NO_SHIMMER_FPS, &format!("and draw no frames for it: {fps:.1} frames/s, CPU {cpu:.0}% over {over:.1?}"));
            live_checks::set_reduced_motion(false);
            crate::window().expect("window").global::<crate::ChatLook>().set_window_shown(false);
            true
        })),
        ("spinner hidden", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(spinners(true).is_empty(), "a covered window turns no spinner");
            live_checks::mark();
            true
        })),
        ("hidden frames", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(1500) {
                return false;
            }
            let (fps, cpu, over) = live_checks::since_mark();
            check(fps <= live_checks::NO_SHIMMER_FPS, &format!("nor draws frames for it: {fps:.1} frames/s, CPU {cpu:.0}% over {over:.1?}"));
            crate::window().expect("window").global::<crate::ChatLook>().set_window_shown(true);
            true
        })),
        ("spinner back", Box::new(move |_, _window, elapsed| {
            if spinners(true).len() < 2 {
                return elapsed > Duration::from_secs(3) && {
                    check(false, "shown again, the spinners turn again");
                    true
                };
            }
            check(true, "shown again, the spinners turn again");
            true
        })),
        ("drawn", Box::new(move |_, window, _| {
            shot(&out2, "updates-02-panel");
            let updates = window.global::<crate::UpdatesBridge>();
            updates.invoke_resolve_decision("d1".into(), "yes".into(), 3);
            check(updates.get_attention().row_data(0).is_some_and(|d| d.pending), "a decision being resolved shows it");
            true
        })),
        ("resolved", Box::new(|_, window, _| {
            let updates = window.global::<crate::UpdatesBridge>();
            if updates.get_attention().row_count() != 1 || window.get_attention() != 1 {
                return false;
            }
            let posted = posts("/decisions/d1/resolve");
            check(
                posted.len() == 1 && posted[0]["body"] == serde_json::json!({"choice": "accepted", "expected_revision": 3}),
                &format!("Deploy accepts the decision at the revision shown: {posted:?}"),
            );
            updates.invoke_cancel_job("j1".into());
            check(window.get_overlay() == "processes" && window.global::<crate::ProcessesBridge>().get_confirm().contains("Index the docs"), &format!("Cancel asks first: {:?}", window.global::<crate::ProcessesBridge>().get_confirm()));
            check(requests("DELETE", "/background-jobs/j1").is_empty(), "nothing is cancelled before the answer");
            headless::press(Key::Return);
            check(updates.get_jobs().row_data(0).is_some_and(|j| j.pending), "the job's cancel is in flight");
            true
        })),
        ("cancelled", Box::new(move |_, window, _| {
            if requests("DELETE", "/background-jobs/j1").len() != 1 || window.global::<crate::UpdatesBridge>().get_jobs().row_data(0).is_some_and(|j| j.pending) {
                return false;
            }
            check(true, "the cancel reaches the Host");
            headless::press(Key::Escape);
            true
        })),
        ("cancel closed", Box::new(move |_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(window.get_updates_focused(), "Escape closes the panel; the Updates have the keyboard back");
            gets.set(requests("GET", "/attention").len());
            headless::press(Key::F5);
            true
        })),
        ("refreshed", Box::new(move |app, window, _| {
            if requests("GET", "/attention").len() <= attention_gets.get() || app.engine.borrow().updates_loading() {
                return false;
            }
            check(true, "F5 reloads the updates");
            window.global::<crate::UpdatesBridge>().invoke_open_report("doc1".into());
            true
        })),
        ("report", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" || elapsed < Duration::from_millis(300) {
                return false;
            }
            let blocks: Vec<crate::MessageBlock> = window.global::<crate::ReportBridge>().get_blocks().iter().collect();
            check(window.global::<crate::ReportBridge>().get_title() == "Findings" && window.global::<crate::ReportBridge>().get_summary() == "What we found" && !window.global::<crate::ReportBridge>().get_html(), "Read opens the report with its title and summary");
            check(blocks.len() == 2 && blocks[0].kind == "heading" && blocks[1].kind == "prose", &format!("its Markdown body: {:?}", blocks.iter().map(|b| b.kind.clone()).collect::<Vec<_>>()));
            shot(&out3, "updates-03-report");
            headless::press(Key::Escape);
            true
        })),
        ("report closed", Box::new(|_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(window.get_surface() == "updates" && window.get_updates_focused(), "Escape closes the report, back on the Updates");
            window.global::<crate::UpdatesBridge>().invoke_open_report("html1".into());
            let heading = window.global::<crate::ReportBridge>().get_blocks().row_data(0);
            check(window.global::<crate::ReportBridge>().get_html() && heading.is_some_and(|b| b.kind == "heading"), "an HTML report reads as its headings and text");
            if window.global::<crate::ArtifactPanelBridge>().get_open() {
                window.global::<crate::ArtifactPanelBridge>().invoke_close();
                check(window.get_overlay().is_empty(), "closing the side panel closes the report");
            } else {
                click_at(window, 60.0, 400.0);
                check(window.get_overlay().is_empty(), "a click outside closes the report");
            }
            headless::press(Key::Escape);
            true
        })),
        ("chats", Box::new(|_, window, _| {
            if window.get_surface() != "chats" || !report().composer_focused {
                return false;
            }
            check(true, "Escape goes back to the chats, ready to type");
            window.invoke_surface_chosen("updates".into());
            check(window.get_surface() == "updates", "the rail's Updates button opens them again");
            let mike = window.get_chats().iter().find(|r| r.session == "mike").map_or(0, |r| r.queue);
            check(mike == 1, &format!("the explorer numbers the attention queue: Mike, with a pending decision, is next ({mike})"));
            headless::press_with(&[Key::Control], "j");
            true
        })),
        ("next attention", Box::new(move |app, window, elapsed| {
            if app.engine.borrow().selected_session() != "mike" || window.get_surface() != "chats" || elapsed < Duration::from_millis(400) {
                return false;
            }
            check(report().composer_focused, "Ctrl+J opens Mike's chat, whose decision is still pending, ready to type");
            shot(&out4, "updates-04-next-attention");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check teams --out DIR`: Ctrl+3 opens the Teams on the first team;
/// a team is created, selected and edited, a member added and removed,
/// nudging switched, the delete dialog closed by Escape and a click outside
/// and then confirmed, and Escape goes back to the chats.
fn teams_check(out: String) {
    use slint::platform::Key;
    let (out1, out2, out3, out4) = (out.clone(), out.clone(), out.clone(), out);
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control], "3");
            true
        })),
        ("open", Box::new(move |_, window, elapsed| {
            let teams = window.global::<crate::TeamsBridge>();
            if window.get_surface() != "teams" || teams.get_messages().row_count() != 1 || teams.get_loading() || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(window.get_teams_focused() && window.get_keyboard_mode() == "TEAMS", "Ctrl+3 opens the Teams with the keyboard in them");
            let members: Vec<crate::TeamMemberView> = teams.get_members().iter().collect();
            check(
                teams.get_selected() == "t1" && teams.get_title() == "Core" && members.len() == 1 && members[0].name == "Rachel",
                "the first team shows with its member",
            );
            check(teams.get_messages().row_data(0).is_some_and(|m| m.text == "Standup at 9"), "and its messages");
            shot(&out1, "teams-01-panel");
            teams.invoke_action("grouping".into(), "".into());
            check(!teams.get_grouped(), "the list can go flat");
            teams.invoke_action("grouping".into(), "".into());
            teams.invoke_action("create".into(), "".into());
            check(window.get_overlay() == "team-create", "New team opens the create dialog");
            headless::type_text("Ops");
            headless::press(Key::Return);
            true
        })),
        ("created", Box::new(|_, window, _| {
            let teams = window.global::<crate::TeamsBridge>();
            if teams.get_list().row_count() != 2 || teams.get_loading() {
                return false;
            }
            let posted = posts("/teams");
            check(window.get_overlay().is_empty() && posted.len() == 1 && posted[0]["body"]["name"] == "Ops", &format!("Enter creates the team: {posted:?}"));
            teams.invoke_action("select".into(), "t2".into());
            true
        })),
        ("selected", Box::new(|_, window, _| {
            let teams = window.global::<crate::TeamsBridge>();
            if teams.get_selected() != "t2" || teams.get_loading() {
                return false;
            }
            check(teams.get_title() == "Ops" && teams.get_messages().row_count() == 0, "choosing it shows it, with no messages yet");
            teams.invoke_action("edit".into(), "".into());
            check(window.get_overlay() == "team-edit" && teams.get_leaders().row_count() == 1, "Edit opens the dialog; with no members only No leader");
            headless::press(Key::End);
            headless::type_text(" crew");
            headless::press(Key::Tab);
            headless::type_text("#2a7");
            true
        })),
        ("edit drawn", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            shot(&out2, "teams-02-edit");
            headless::press(Key::Return);
            true
        })),
        ("edited", Box::new(|_, window, _| {
            let posted = posts("/teams/t2");
            if posted.is_empty() || !window.get_overlay().is_empty() {
                return false;
            }
            check(posted[0]["body"] == serde_json::json!({"name": "Ops crew", "color": "#2a7", "leader": ""}), &format!("Enter saves the name and colour: {:?}", posted[0]["body"]));
            let teams = window.global::<crate::TeamsBridge>();
            teams.invoke_action("add-member".into(), "".into());
            check(window.get_overlay() == "team-member" && teams.get_agents().row_count() == 2, "+ member offers the roster's agents");
            teams.set_agent_index(1);
            true
        })),
        ("member drawn", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            shot(&out3, "teams-03-member");
            let teams = window.global::<crate::TeamsBridge>();
            teams.invoke_member_added(teams.get_agent_index());
            true
        })),
        ("member added", Box::new(|_, window, _| {
            let teams = window.global::<crate::TeamsBridge>();
            let members: Vec<crate::TeamMemberView> = teams.get_members().iter().collect();
            if members.len() != 1 || teams.get_title() != "Ops crew" {
                return false;
            }
            check(members[0].name == "Mike" && posts("/teams/t2/members")[0]["body"]["agent_id"] == "a2", "Mike joins the renamed team");
            teams.invoke_action("remove-member".into(), "a2".into());
            true
        })),
        ("member removed", Box::new(|_, window, _| {
            let teams = window.global::<crate::TeamsBridge>();
            if teams.get_members().row_count() != 0 || requests("DELETE", "/teams/t2/members/a2").is_empty() {
                return false;
            }
            check(true, "removing him reaches the Host");
            teams.invoke_action("nudging".into(), "".into());
            teams.invoke_action("delete".into(), "".into());
            check(window.get_overlay() == "team-delete", "Delete asks first");
            true
        })),
        ("delete drawn", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            let nudged = posts("/team-nudging");
            check(nudged.len() == 1 && nudged[0]["body"] == serde_json::json!({"team_id": "t2", "nudge_enabled": true}), "nudging switches on");
            shot(&out4, "teams-04-delete");
            headless::press(Key::Escape);
            check(window.get_overlay().is_empty() && window.get_teams_focused(), "Escape closes the dialog, back on the Teams");
            let teams = window.global::<crate::TeamsBridge>();
            teams.invoke_action("delete".into(), "".into());
            click_at(window, 60.0, 400.0);
            check(window.get_overlay().is_empty(), "so does a click outside");
            teams.invoke_action("delete".into(), "".into());
            teams.invoke_deleted();
            true
        })),
        ("deleted", Box::new(|_, window, _| {
            let teams = window.global::<crate::TeamsBridge>();
            if teams.get_list().row_count() != 1 || teams.get_loading() || teams.get_selected() != "t1" {
                return false;
            }
            check(requests("DELETE", "/teams/t2").len() == 1, "the team is deleted and the first one shows again");
            headless::press(Key::Escape);
            true
        })),
        ("back", Box::new(|_, window, _| {
            if window.get_surface() != "chats" || !report().composer_focused {
                return false;
            }
            check(true, "Escape goes back to the chats, ready to type");
            true
        })),
    ];
    run_stages(stages);
}
