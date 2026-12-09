//! Opening artifacts in the panel or browser, HTML form serving, and whole-artifact hydration.

use std::time::Duration;

use clarp_core::tr;
use serde_json::Value;
use slint::ComponentHandle;

use crate::{App, AppWindow};

use super::downloads::{download, open_directory};
use super::navigation::RETURN_TO_CHAT;
use super::*;

pub fn open(app: &App, window: &AppWindow, id: &str) {
    // A failed turn's card: its buttons and Details.
    if crate::turn_error_view::open(app, window, id) {
        return;
    }
    if id.starts_with("receipt:") {
        show_decision(app, id);
        return;
    }
    if toggles(id) {
        toggle_live(app, id);
        return;
    }
    let Some(artifact) = artifact(app, id) else { return };
    *app.artifact_cursor.borrow_mut() = id.to_owned();
    // A summary list left the form's body out: it opens once it is read.
    if text(&artifact, "type") == "html_form" && !clarp_core::artifact_summary::complete(&artifact) {
        await_whole(app, id, Then::Open);
        app.refresh(&[Change::Updates]);
        return;
    }
    let network = network_grant(&artifact);
    match text(&artifact, "type").as_str() {
        // When in-panel HTML preview is enabled (Standard mode by default, or
        // explicitly On), open HTML forms and rich reports inside the right-hand
        // side panel with a lazy child WebView; otherwise open in the system browser.
        "html_form" if opens_in_browser(&artifact) && clarp_core::prefs::in_panel_webview_enabled(app.engine.borrow().settings()) => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        // A form, and a report with pictures or layout, open in the
        // browser: a report on a bridge-free page that may reach the web
        // over HTTPS (form_server::REPORT_POLICY), a form under its exact
        // grants. A plain report is Clarp's quick preview (B: the browser).
        "html_form" if opens_in_browser(&artifact) => {
            let interactive = !is_report(&artifact);
            let version = artifact.get("version").cloned().unwrap_or(Value::Null);
            let events = {
                let mut engine = app.engine.borrow_mut();
                if !interactive || !engine.form_events_supported() {
                    None
                } else {
                    match engine.open_form_events(id, &version) {
                        Ok(key) => Some(crate::form_server::Events { store: engine.form_event_store(), key, origin: engine.form_event_origin() }),
                        Err(error) => {
                            eprintln!("clarp-slint: the form's event log is unavailable: {error}");
                            // i18n: form card status: the form's event recording failed; {} is the error
                            engine.set_artifact_status(id, &tr!("Event log: {}", error));
                            None
                        }
                    }
                }
            };
            let owner_origin = app.engine.borrow().form_event_origin();
            match crate::form_server::serve(id, version, &text(&artifact, "content"), events, &network, interactive, &owner_origin) {
                Ok(url) => {
                    let kind = if interactive { "form" } else { "report" };
                    eprintln!("clarp-slint: opening the {kind} {id} in the browser (pid {}); window {}", std::process::id(), window_state(window));
                    crate::view::open_page(&url);
                    watch_window(id);
                }
                Err(error) => {
                    eprintln!("clarp-slint: {error}");
                    // i18n: artifact card status: the form or report did not open; {} is the reason
                    app.engine.borrow_mut().set_artifact_problem(id, &tr!("Not opened: {}", error));
                }
            }
        }
        // A decision is answered with its digits: opening it puts the
        // chat's keyboard on it.
        "decision" | "question" => app.focus_transcript(),
        "video" => download(app, &artifact, "video"),
        "file" if crate::artifact_panel::is_pdf_artifact(&artifact)
            && clarp_core::prefs::in_panel_webview_enabled(app.engine.borrow().settings()) =>
        {
            crate::artifact_panel::open_pdf(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        "file" => download(app, &artifact, "file"),
        "directory" => open_directory(app, &artifact),
        "workflow_run" => crate::open_link(&text(&artifact, "run_url")),
        "audio" => {
            let url = text(&artifact, "url");
            match host_path(&url) {
                Some(path) => {
                    let path = path.to_owned();
                    crate::platform::audio::with(|audio| audio.toggle_media(id, &path));
                }
                None => eprintln!("clarp-slint: not playing {url}: only the Host's media plays"),
            }
        }
        "plan" if detail(app, id).is_some() || clarp_core::artifact_summary::plan_marker(&artifact).is_some() => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        "code_change" | "data" | "release" if detail(app, id).is_some() => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        // Not report_for_artifact: it sanitizes the whole body to answer.
        _ if artifact.as_object().is_some_and(clarp_core::text::artifact_is_viewable_report) => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        // Nothing to open: Enter only selects.
        _ => {}
    }
    app.refresh(&[Change::Updates]);
}

/// Whether the window is shown, for the log around a browser open.
fn window_state(window: &AppWindow) -> String {
    let w = window.window();
    format!("visible={} minimized={} maximized={} fullscreen={}", w.is_visible(), w.is_minimized(), w.is_maximized(), w.is_fullscreen())
}

/// The window two seconds after a page opened, to tell a hidden or
/// minimized window from one the compositor took out of view.
fn watch_window(id: &str) {
    let id = id.to_owned();
    slint::Timer::single_shot(Duration::from_secs(2), move || {
        if let Some(window) = crate::window() {
            eprintln!("clarp-slint: 2 s after opening {id}: window {}", window_state(&window));
        }
    });
}

/// Whether HTML would lose much as Markdown: pictures, styling, scripts,
/// tables, media or frames. Case-insensitive, without copying the page.
pub fn rich_html(html: &str) -> bool {
    const TAGS: &[&str] = &["img", "style", "script", "svg", "canvas", "video", "audio", "iframe", "table", "link", "picture"];
    let bytes = html.as_bytes();
    html.match_indices('<').any(|(at, _)| {
        let rest = &bytes[at + 1..];
        TAGS.iter().any(|tag| {
            rest.len() > tag.len()
                && rest[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
                && !rest[tag.len()].is_ascii_alphanumeric()
        })
    })
}

thread_local! {
    /// rich_html per report and version, as cards are built on every refresh.
    static RICH: std::cell::RefCell<std::collections::HashMap<String, bool>> = std::cell::RefCell::default();
}

/// The origins a form or report may reach (Host contract 59): top-level,
/// as both list representations have it (flat-v1 has no `payload`).
pub(super) fn network_grant(artifact: &Value) -> Value {
    artifact.get("connect_origins").cloned().unwrap_or(Value::Null)
}

/// What O on an html_form does: a form, or a report with pictures or
/// layout, opens in the browser; a plain report in Clarp's preview.
pub(super) fn opens_in_browser(artifact: &Value) -> bool {
    if !is_report(artifact) {
        return true;
    }
    let key = format!("{}\u{0}{}\u{0}{}", text(artifact, "artifact_id"), artifact.get("version").unwrap_or(&Value::Null), text(artifact, "updated_at"));
    if let Some(rich) = RICH.with(|r| r.borrow().get(&key).copied()) {
        return rich;
    }
    // Not read yet (a summary row): decided when it opens, not cached.
    if artifact.get("content").is_none() {
        return false;
    }
    let rich = rich_html(artifact.get("content").and_then(Value::as_str).unwrap_or_default());
    RICH.with(|r| r.borrow_mut().insert(key, rich));
    rich
}

/// Serves an HTML form, HTML report, or standalone SVG artifact on the local
/// loopback `form_server` and returns its URL (never exposing Host auth tokens).
pub fn serve_html_url(app: &App, id: &str) -> Option<String> {
    let artifact = artifact(app, id)?;
    let kind = text(&artifact, "type");
    if kind == "html_form" && !clarp_core::artifact_summary::complete(&artifact) {
        return None;
    }
    let content = artifact.get("content").and_then(Value::as_str).unwrap_or_default();
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_svg = trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("<svg");
    let is_html = match kind.as_str() {
        "html_form" => true,
        "document" | "research" | "file" => is_svg || clarp_core::text::looks_like_html_report(trimmed),
        _ => is_svg,
    };
    if !is_html {
        return None;
    }
    let interactive = kind == "html_form" && !is_report(&artifact);
    let version = artifact.get("version").cloned().unwrap_or(Value::Null);
    let network = if interactive { network_grant(&artifact) } else { Value::Null };
    let events = if !interactive {
        None
    } else {
        let mut engine = app.engine.borrow_mut();
        if !engine.form_events_supported() {
            None
        } else {
            match engine.open_form_events(id, &version) {
                Ok(key) => Some(crate::form_server::Events {
                    store: engine.form_event_store(),
                    key,
                    origin: engine.form_event_origin(),
                }),
                Err(error) => {
                    eprintln!("clarp-slint: the form's event log is unavailable: {error}");
                    // i18n: form card status: the form's event recording failed; {} is the error
                    engine.set_artifact_status(id, &tr!("Event log: {}", error));
                    None
                }
            }
        }
    };
    let owner_origin = app.engine.borrow().form_event_origin();
    let wrapped;
    let body = if is_svg && !interactive {
        wrapped = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><style>html,body{{margin:0;padding:12px;display:flex;align-items:center;justify-content:center;min-height:100vh;box-sizing:border-box;background:#ffffff;}}svg{{max-width:100%;height:auto;}}</style></head><body>{trimmed}</body></html>"
        );
        wrapped.as_str()
    } else {
        content
    };
    match crate::form_server::serve(id, version, body, events, &network, interactive, &owner_origin) {
        Ok(url) => Some(url),
        Err(error) => {
            eprintln!("clarp-slint: {error}");
            // i18n: artifact card status: the form or report did not open; {} is the reason
            app.engine.borrow_mut().set_artifact_problem(id, &tr!("Not opened: {}", error));
            None
        }
    }
}

/// An HTML report's whole page in a new browser window, whatever O does
/// with it: a read-only html_form, or a document or research written in
/// HTML, on the bridge-free report page. A form opens with its events and grants.
pub fn open_in_browser(app: &App, id: &str) -> bool {
    let Some(artifact) = artifact(app, id) else { return false };
    let kind = text(&artifact, "type");
    if kind == "html_form" && !clarp_core::artifact_summary::complete(&artifact) {
        await_whole(app, id, Then::Browser);
        app.refresh(&[Change::Updates]);
        return true;
    }
    let Some(url) = serve_html_url(app, id) else {
        eprintln!("clarp-slint: {id} ({kind}) has no HTML page to open");
        return false;
    };
    eprintln!("clarp-slint: opening {id} in the browser (pid {})", std::process::id());
    crate::view::open_page(&url);
    watch_window(id);
    true
}

/// B, or Ctrl+K's "Open in browser": the report on screen in Clarp's
/// viewer, else the selected card, else the latest HTML report on screen.
pub fn open_in_browser_here(app: &App, window: &AppWindow) -> bool {
    if window.get_overlay() == "report" {
        return open_in_browser(app, &crate::updates_view::current_report());
    }
    if let Some(id) = selected(app) {
        return open_in_browser(app, &id);
    }
    let html = |id: &String| artifact_quiet(app, id).is_some_and(|a| {
        let content = a.get("content").and_then(Value::as_str).unwrap_or_default();
        match text(&a, "type").as_str() {
            "html_form" => is_report(&a),
            "document" | "research" => clarp_core::text::looks_like_html_report(content),
            _ => false,
        }
    });
    match on_screen(app).into_iter().rev().find(html) {
        Some(id) => open_in_browser(app, &id),
        None => false,
    }
}

/// What to do with a card once its body is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    Open,
    Browser,
}

thread_local! {
    /// The card waiting for its body (a summary row's form or report).
    static AWAITING: std::cell::RefCell<Option<(String, Then)>> = const { std::cell::RefCell::new(None) };
}

/// Asks for the card's left-out body; it opens when it is in.
fn await_whole(app: &App, id: &str, then: Then) {
    let state = app.engine.borrow_mut().need_artifact(id);
    if let Some((previous, _)) = AWAITING.with(|a| a.borrow_mut().replace((id.to_owned(), then))).filter(|(p, _)| p != id) {
        app.engine.borrow_mut().release_artifact(&previous);
        app.engine.borrow_mut().set_artifact_status(&previous, "");
    }
    if matches!(state, clarp_engine::Hydration::Loading | clarp_engine::Hydration::Omitted) {
        // i18n: artifacts gallery footer while it loads
        app.engine.borrow_mut().set_artifact_status(id, &tr!("Loading…"));
    }
}

/// After the engine's changes: the card waiting for its body opens once it
/// is in, or says why it cannot.
pub fn settle_hydration(app: &App) {
    use clarp_engine::Hydration;
    let Some((id, then)) = AWAITING.with(|a| a.borrow().clone()) else { return };
    let state = app.engine.borrow().artifact_hydration(&id);
    if matches!(state, Hydration::Loading | Hydration::Omitted) {
        return;
    }
    AWAITING.with(|a| a.borrow_mut().take());
    app.engine.borrow_mut().release_artifact(&id);
    match state {
        Hydration::Ready => {
            app.engine.borrow_mut().set_artifact_status(&id, "");
            // Opened after this refresh, as a key press would.
            slint::Timer::single_shot(Duration::ZERO, move || {
                let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
                match then {
                    Then::Open => open(&app, &window, &id),
                    Then::Browser => {
                        open_in_browser(&app, &id);
                    }
                }
            });
        }
        // i18n: artifact card status: its full content did not load; {} is why
        Hydration::Failed(why) => app.engine.borrow_mut().set_artifact_problem(&id, &tr!("Not loaded: {}", why)),
        // Deleted: the engine took its card away and said so.
        Hydration::Gone | Hydration::Unknown | Hydration::Loading | Hydration::Omitted => {}
    }
}

fn artifact_quiet(app: &App, id: &str) -> Option<Value> {
    app.engine.borrow().update_artifacts().iter().find(|a| text(a, "artifact_id") == id).cloned()
}

/// An HTML form artifact's body for the report viewer, read as Markdown
/// straight from its HTML. The viewer keeps text and links only, so the
/// Host-resource sanitizing of report_for_artifact (capture regexes over
/// every data: picture and font) would be thrown away; on a 1.16 MB report
/// it held the window for seconds.
pub fn html_report(app: &App, id: &str) -> Option<clarp_core::json::Object> {
    let artifact = app.engine.borrow().artifact_by_id(id)?;
    let content = artifact.get("content").and_then(Value::as_str)?;
    if text(&artifact, "type") != "html_form" || content.trim().is_empty() || !clarp_core::text::looks_like_html_report(content) {
        return None;
    }
    let body = crate::updates_view::html_markdown(content);
    serde_json::json!({
        "artifact_id": id,
        "title": text(&artifact, "title"),
        "summary": text(&artifact, "summary"),
        "type": "html_form",
        "isHtml": true,
        "converted": true,
        "body": body,
        "rawSource": content,
    })
        .as_object()
        .cloned()
}

/// A countdown's target on the cards' clock, and its date in the target's
/// own offset (the Host requires one) with the zone it names.
