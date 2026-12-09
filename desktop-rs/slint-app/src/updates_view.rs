//! The Updates surface (UpdatesPanel.qml) and the report viewer
//! (ReportView.qml): engine state turned into their Slint models, and what
//! their buttons do. An agent's processes are `processes_view`.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::json::{self, Object};
use clarp_engine::Change;
use serde_json::Value;
use slint::{ComponentHandle, ModelRc};

use crate::{
    App, AppWindow, ArtifactView, AttentionView, JobView, MessageBlock, StoryBubble,
    UpdatesBridge, commands, pump_now,
};
use clarp_core::tr;

// i18n-screen: updates

/// Maximum parsed report block models cached in RAM for instant re-opening
/// and Next/Prev stepping across reports, plans, and documents.
const REPORT_CACHE_CAP: usize = 16;

type ReportCacheKey = (String, bool, u64, usize);
type CachedReportBody = (Vec<MessageBlock>, Vec<String>);

fn report_cache_key(id: &str, convert_html: bool, body: &str) -> ReportCacheKey {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    (id.to_owned(), convert_html, hasher.finish(), body.len())
}

thread_local! {
    /// The artifact the report viewer shows ("" for none).
    static REPORT: RefCell<String> = const { RefCell::new(String::new()) };
    /// Reloads the updates every 10 s while they show (as the QML Timer).
    static POLL: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// Artifact armed for two-click deletion on Updates.
    static ARMED_DELETE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Fingerprint of the last rendered report so background `Change::Updates`
    /// ticks skip re-converting HTML, re-parsing Markdown, and rebuilding
    /// `MessageBlock` models when the open report did not change.
    static LAST_REPORT: RefCell<Option<ReportFingerprint>> = const { RefCell::new(None) };
    /// Bounded LRU cache of parsed report blocks and extracted links so
    /// switching between reports or reopening a document skips Markdown/HTML parsing.
    static REPORT_BLOCKS_CACHE: RefCell<crate::model_sync::LruCache<ReportCacheKey, CachedReportBody>> =
        RefCell::new(crate::model_sync::LruCache::new(REPORT_CACHE_CAP));
}

/// Drops cached parsed report blocks when no report is open and the window is
/// hidden or occluded.
pub(crate) fn trim_caches() {
    if REPORT.with(|r| r.borrow().is_empty()) {
        REPORT_BLOCKS_CACHE.with(|cache| cache.borrow_mut().clear());
    }
}

#[derive(PartialEq, Eq)]
struct ReportFingerprint {
    id: String,
    title: String,
    summary: String,
    kind: String,
    html: bool,
    raw_source: String,
    body: String,
}

fn text(object: &Object, key: &str) -> String {
    json::js_string(object.get(key))
}

/// The first of `keys` that is set, else `fallback`.
fn first(object: &Object, keys: &[&str], fallback: &str) -> String {
    keys.iter().map(|k| text(object, k)).find(|v| !v.is_empty()).unwrap_or_else(|| fallback.to_owned())
}

fn active_job(status: &str) -> bool {
    matches!(status, "queued" | "running" | "active")
}

fn attention_view(engine: &clarp_engine::Engine, item: &Object) -> AttentionView {
    let id = text(item, "decision_id");
    AttentionView {
        pending: engine.update_action_pending("decision", &id),
        // i18n: updates, a decision without a title (noun)
        title: first(item, &["title"], &tr!("Decision")).into(),
        question: first(item, &["question", "summary"], "").into(),
        context: text(item, "context").into(),
        meta: match text(item, "host") {
            host if host.is_empty() && clarp_core::all_hosts::is_peer_session(&text(item, "session")) => text(item, "agent_name"),
            host if host.is_empty() => format!("{}  ·  {}", text(item, "agent_name"), text(item, "session")),
            host => format!("{}  ·  {host}", text(item, "agent_name")),
        }
        .into(),
        // i18n: decision card, answer button that declines, when the agent names none
        no_label: first(item, &["no_label"], &tr!("answer" => "No")).into(),
        // i18n: decision card, answer button that approves, when the agent names none
        yes_label: first(item, &["yes_label"], &tr!("answer" => "Yes")).into(),
        revision: json::js_number(item.get("revision")) as i32,
        id: id.into(),
    }
}

fn job_view(engine: &clarp_engine::Engine, job: &Object) -> JobView {
    let id = text(job, "job_id");
    let status = text(job, "status");
    JobView {
        pending: engine.update_action_pending("job", &id),
        // i18n: chat list and processes, title of a background job that has none of its own (noun)
        title: first(job, &["title", "kind"], &tr!("Background job")).into(),
        detail: text(job, "detail").into(),
        active: active_job(&status),
        failed: status == "failed",
        status: crate::processes_view::status_word(&status).to_uppercase().into(),
        progress: engine.background_job_progress(job) as f32,
        can_cancel: job.get("can_cancel") != Some(&Value::Bool(false)),
        id: id.into(),
    }
}

/// ArtifactSummaryCard.qml.
fn artifact_view(engine: &clarp_engine::Engine, artifact: &Object) -> ArtifactView {
    let kind = first(artifact, &["type"], "item");
    let outcome = first(artifact, &["conclusion", "status"], "unknown");
    let plan = json::object(artifact, "plan");
    let count = |object: &Object, key: &str| json::js_number(object.get(key)).max(0.0) as i64;
    let (total, completed) =
        if kind == "plan" { (count(&plan, "total_count"), count(&plan, "completed_count")) } else { (count(artifact, "total_steps"), count(artifact, "completed_steps")) };
    let progress = match kind.as_str() {
        // i18n: plan or workflow card: steps finished of all; {0} finished, {1} in all
        "plan" | "workflow_run" if total > 0 => tr!("{0} / {1} completed", completed, total),
        // i18n: plan or workflow card: work under way
        "plan" | "workflow_run" if outcome == "active" => tr!("In progress"),
        _ => String::new(),
    };
    let countdown = if kind == "countdown" {
        let zone = text(artifact, "time_zone");
        let at = match chrono::DateTime::parse_from_rfc3339(&text(artifact, "target_at")) {
            Ok(target) => {
                let tag = clarp_core::i18n::current();
                let (day, time) = (clarp_core::i18n::format::date(tag, target.date_naive()), clarp_core::i18n::format::time(tag, target.time(), clarp_core::i18n::format::Clock::H24));
                // i18n: countdown card, the target as a date and time ("Nov 26, 2026 at 14:05"); {0} is the date, {1} the time
                tr!("{0} at {1}", day, time)
            }
            Err(_) => text(artifact, "target_at"),
        };
        if zone.is_empty() { at } else { format!("{at} · {zone}") }
    } else {
        String::new()
    };
    let artifact_id = text(artifact, "artifact_id");
    let can_delete = !artifact_id.is_empty() && !matches!(kind.as_str(), "decision" | "question");
    let confirm_delete = ARMED_DELETE.with(|a| a.borrow().as_deref() == Some(artifact_id.as_str()));
    let deleting = engine.update_action_pending("artifact-discard", &artifact_id);
    ArtifactView {
        id: artifact_id.into(),
        kind: crate::artifacts_view::card_label(&kind).into(),
        failed: matches!(outcome.as_str(), "failed" | "failure" | "timed_out" | "action_required"),
        outcome: match outcome.as_str() {
            // i18n: updates, a successful artifact outcome
            "success" => tr!("Successful"),
            // i18n: updates, a failed artifact outcome
            "failure" => tr!("Failed"),
            other => crate::processes_view::status_word(other),
        }.into(),
        title: first(artifact, &["file_name", "title"], &tr!("Artifact")).into(),
        summary: text(artifact, "summary").into(),
        progress: progress.into(),
        countdown: countdown.into(),
        readable: engine.artifact_is_viewable_report(artifact),
        session: text(artifact, "session").into(),
        form: kind == "html_form",
        can_delete,
        confirm_delete,
        deleting,
    }
}

fn objects(values: &[Value]) -> impl Iterator<Item = &Object> {
    values.iter().filter_map(Value::as_object)
}

/// The artifacts the Updates surface lists. CI runs stay in their chat: the
/// owner cannot act on them here, and a blocked agent asks a question instead.
fn updates_listed(values: &[Value]) -> impl Iterator<Item = &Object> {
    objects(values).filter(|artifact| text(artifact, "type") != "workflow_run")
}

/// Wires `UpdatesBridge` callbacks to the engine and surface actions.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<UpdatesBridge>();
    bridge.on_refresh(|| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().load_updates();
            pump_now(&app);
        }
    });
    bridge.on_resolve_decision(|id, choice, revision| {
        if let Some(app) = crate::app() {
            app.engine
                .borrow_mut()
                .resolve_decision(&id, &choice, i64::from(revision));
            pump_now(&app);
        }
    });
    // Updates' Cancel asks first, in the processes panel on that job.
    bridge.on_cancel_job(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::processes_view::open_job(&app, &window, &id, true);
        }
    });
    bridge.on_job_output(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::processes_view::open_job(&app, &window, &id, false);
        }
    });
    bridge.on_open_report(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_report(&app, &window, &id);
        }
    });
    bridge.on_open_chat(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_chat(&app, &window, &session);
        }
    });
    bridge.on_delete_artifact(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            delete_artifact(&app, &window, &id);
        }
    });
    bridge.on_cancel_delete_artifact(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            cancel_delete_artifact(&app, &window);
        }
    });
}

/// Drops the hidden Updates surface's item models so off-surface layout passes
/// (triggered inside `WindowInner::ensure_tree_instantiated`) never re-shape
/// hundreds of hidden `ArtifactCard`s.
pub fn clear_if_hidden(window: &AppWindow) {
    if window.get_surface() == "updates" {
        return;
    }
    let bridge = window.global::<UpdatesBridge>();
    crate::model_sync::clear_model_rc(&bridge.get_stories(), |m| bridge.set_stories(m));
    crate::model_sync::clear_model_rc(&bridge.get_attention(), |m| bridge.set_attention(m));
    crate::model_sync::clear_model_rc(&bridge.get_jobs(), |m| bridge.set_jobs(m));
    crate::model_sync::clear_model_rc(&bridge.get_artifacts(), |m| bridge.set_artifacts(m));
}

/// Rebuilds the surface's lists from the engine when Updates is visible;
/// off-surface, only keeps the nav-rail attention badge current.
pub fn show(app: &App, window: &AppWindow) {
    let engine = app.engine.borrow();
    let attention_count = engine.attention_count() as i32;
    if window.get_attention() != attention_count {
        window.set_attention(attention_count);
    }
    if window.get_surface() != "updates" {
        clear_if_hidden(window);
        return;
    }
    let story_groups = engine.story_groups();
    let attention: Vec<AttentionView> = objects(engine.attention_items()).map(|i| attention_view(&engine, i)).collect();
    let jobs: Vec<JobView> = objects(engine.background_jobs()).map(|j| job_view(&engine, j)).collect();
    let artifacts: Vec<ArtifactView> = updates_listed(engine.update_artifacts()).map(|a| artifact_view(&engine, a)).collect();
    let loading = engine.updates_loading();
    let err = engine.updates_error().to_owned();
    drop(engine);
    let stories: Vec<StoryBubble> = story_groups
        .into_iter()
        .map(|g| StoryBubble {
            portrait: crate::avatar_view::portrait(app, &g.session, 42.0),
            initial: crate::view::initial(&g.agent_name),
            session: g.session.into(),
            name: g.agent_name.into(),
            unseen: g.unseen_count > 0,
            count: g.slides.len() as i32,
        })
        .collect();
    let bridge = window.global::<UpdatesBridge>();
    crate::model_sync::sync_model_rc(&bridge.get_stories(), stories, |m| bridge.set_stories(m));
    crate::model_sync::sync_model_rc(&bridge.get_attention(), attention, |m| bridge.set_attention(m));
    crate::model_sync::sync_model_rc(&bridge.get_jobs(), jobs, |m| bridge.set_jobs(m));
    crate::model_sync::sync_model_rc(&bridge.get_artifacts(), artifacts, |m| bridge.set_artifacts(m));
    if bridge.get_loading() != loading {
        bridge.set_loading(loading);
    }
    if bridge.get_error() != err.as_str() {
        bridge.set_error(err.into());
    }
}

/// Ctrl+2 or the rail: shows the surface, reloads it and keeps it fresh.
pub fn open(app: &App, window: &AppWindow) {
    window.set_surface("updates".into());
    crate::org_view::clear_if_hidden(window);
    app.engine.borrow_mut().load_updates();
    show(app, window);
    crate::motion::sync(app, window);
    window.invoke_focus_updates();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(10), || {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
        if window.get_surface() != "updates" {
            POLL.with(|p| p.borrow_mut().take());
            return;
        }
        // Each list as its interval allows: the events keep them current.
        app.engine.borrow_mut().poll_updates();
        pump_now(&app);
    });
    POLL.with(|p| *p.borrow_mut() = Some(timer));
}

/// What the engine's changes mean here: the lists, the rail's badge, an
/// open report and an open processes panel.
pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if changes.contains(&Change::Updates) {
        show(app, window);
        crate::artifacts_view::settle_hydration(app);
        crate::artifact_panel::settle_inline_fetches(app, window);
        if *app.overlay.borrow() == "report" && !REPORT.with(|r| r.borrow().is_empty()) {
            show_report(app, window);
        }
        commands::show_hints(app, window);
    }
    let processes = changes.iter().any(|c| matches!(c, Change::Processes | Change::Roster | Change::Updates | Change::Stopped(_)));
    if processes {
        crate::processes_view::show(app, window);
    }
}

/// A panel's "Open chat": the chat, on the chats surface, ready to type.
pub fn open_chat(app: &Rc<App>, window: &AppWindow, session: &str) {
    ARMED_DELETE.with(|a| *a.borrow_mut() = None);
    if session.is_empty() {
        return;
    }
    app.engine.borrow_mut().select(session);
    window.set_surface("chats".into());
    clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::intentions_view::clear_if_hidden(window);
    crate::dashboards_view::clear_if_hidden(window);
    pump_now(app);
    app.focus_composer();
    commands::show_hints(app, window);
    crate::motion::sync(app, window);
}

/// Two-step deletion on Updates: first click arms confirmation, second deletes.
pub fn delete_artifact(app: &Rc<App>, window: &AppWindow, artifact_id: &str) {
    if artifact_id.is_empty() {
        return;
    }
    let already_armed = ARMED_DELETE.with(|a| a.borrow().as_deref() == Some(artifact_id));
    if !already_armed {
        ARMED_DELETE.with(|a| *a.borrow_mut() = Some(artifact_id.to_owned()));
        show(app, window);
        return;
    }
    ARMED_DELETE.with(|a| *a.borrow_mut() = None);
    let updated_at = {
        let engine = app.engine.borrow();
        engine.artifact_by_id(artifact_id).map(|v| json::js_number(v.get("updated_at")) as i64).unwrap_or(0)
    };
    app.engine.borrow_mut().discard_artifact(artifact_id, updated_at);
    show(app, window);
    pump_now(app);
}

pub fn cancel_delete_artifact(app: &App, window: &AppWindow) {
    ARMED_DELETE.with(|a| *a.borrow_mut() = None);
    show(app, window);
}

/// Ctrl+J / N: the next chat that wants the user.
pub fn next_attention(app: &Rc<App>, window: &AppWindow) {
    // A snoozed chat waits its turn out: Ctrl+J passes it by.
    let session = crate::triage::attention_queue(&app.engine.borrow()).into_iter().next().unwrap_or_default();
    if !session.is_empty() {
        open_chat(app, window, &session);
    }
}

// ---- the report viewer ------------------------------------------------------

pub fn open_report(app: &App, window: &AppWindow, artifact_id: &str) {
    REPORT.with(|r| *r.borrow_mut() = artifact_id.to_owned());
    commands::open_overlay(app, window, "report");
    // What a summary list left out (a report's body, a plan's history) is
    // read now, and again if it changes while it shows.
    app.engine.borrow_mut().set_artifact_in_view(Some(artifact_id));
    let started = std::time::Instant::now();
    show_report(app, window);
    eprintln!("clarp-slint: report {artifact_id} shown in {} ms ({} blocks)", started.elapsed().as_millis(), slint::Model::row_count(&window.get_report_blocks()));
    // The keyboard reads it (arrows, Page keys, 1-9 for its links).
    window.invoke_focus_report();
}

thread_local! {
    /// The open report's links, in order (1-9 open them).
    static REPORT_LINKS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The web links of a Markdown body, in order, once each.
fn links(markdown: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for (at, _) in markdown.match_indices("](") {
        let rest = &markdown[at + 2..];
        let Some(end) = rest.find(')') else { continue };
        let url = rest[..end].trim();
        if (url.starts_with("https://") || url.starts_with("http://")) && !found.iter().any(|f| f == url) {
            found.push(url.to_owned());
        }
    }
    found
}

/// The report the viewer shows (or showed last).
pub fn current_report() -> String {
    REPORT.with(|r| r.borrow().clone())
}

/// Clears the active report id when the side panel switches to a non-report
/// item (PDF, image, list, code block) or closes, so `Change::Updates` never
/// clobbers the panel with an earlier report.
pub fn clear_current_report() {
    REPORT.with(|r| r.borrow_mut().clear());
    LAST_REPORT.with(|r| *r.borrow_mut() = None);
}

/// 1-9 in the report: opens its link.
pub fn open_report_link(index: i32) {
    let url = REPORT_LINKS.with(|l| usize::try_from(index).ok().and_then(|i| l.borrow().get(i).cloned()));
    if let Some(url) = url {
        crate::open_link(&url);
    }
}

/// The report's title, summary and body (Markdown blocks) for the viewer.
fn show_report(app: &App, window: &AppWindow) {
    let id = REPORT.with(|r| r.borrow().clone());
    if !report_body_in(app, window, &id) {
        return;
    }
    // What a card stands for (a plan, research with its sources...),
    // else the artifact's report body.
    let report = crate::artifacts_view::detail(app, &id)
        .or_else(|| crate::artifacts_view::html_report(app, &id))
        .or_else(|| app.engine.borrow().report_for_artifact(&id))
        .unwrap_or_default();
    let html_flag = json::boolean(&report, "isHtml");
    let body = text(&report, "body");
    let raw_source = {
        let raw = text(&report, "rawSource");
        if raw.is_empty() { body.clone() } else { raw }
    };
    let is_svg = {
        let t = raw_source.trim_start();
        t.len() >= 4 && t[..4].eq_ignore_ascii_case("<svg")
    };
    let html = html_flag || is_svg;
    let title = text(&report, "title");
    let summary = text(&report, "summary");
    let kind = text(&report, "kind");
    let fingerprint = ReportFingerprint {
        id: id.clone(),
        title: title.clone(),
        summary: summary.clone(),
        kind: kind.clone(),
        html,
        raw_source: raw_source.clone(),
        body: body.clone(),
    };
    let panel_open = window.global::<crate::ArtifactPanelBridge>().get_open();
    if panel_open && LAST_REPORT.with(|r| r.borrow().as_ref() == Some(&fingerprint)) {
        return;
    }
    let convert_html = html_flag && !json::boolean(&report, "converted");
    let cache_key = report_cache_key(&id, convert_html, &body);
    let (blocks, found) = REPORT_BLOCKS_CACHE
        .with(|cache| cache.borrow_mut().get_cloned(&cache_key))
        .unwrap_or_else(|| {
            let markdown = if convert_html { html_markdown(&body) } else { body };
            let blocks: Vec<MessageBlock> = crate::view::coalesce_plain_prose(
                clarp_engine::blocks::blocks(&markdown)
                    .iter()
                    .map(|b| crate::view::message_block(b, false))
                    .collect(),
            );
            let found = links(&markdown);
            REPORT_BLOCKS_CACHE.with(|cache| {
                cache.borrow_mut().insert(cache_key, (blocks.clone(), found.clone()));
            });
            (blocks, found)
        });
    let link_count = found.len() as i32;
    crate::model_sync::sync_model_rc(&window.get_report_blocks(), blocks, |m| window.set_report_blocks(m));
    let blocks_model = window.get_report_blocks();
    if window.get_report_links() != link_count {
        window.set_report_links(link_count);
    }
    REPORT_LINKS.with(|l| *l.borrow_mut() = found);
    if window.get_report_title() != title.as_str() {
        window.set_report_title(title.clone().into());
    }
    if window.get_report_summary() != summary.as_str() {
        window.set_report_summary(summary.clone().into());
    }
    if window.get_report_html() != html {
        window.set_report_html(html);
    }
    // Its whole page, with pictures and layout, is a key away.
    if window.get_report_browser() != html {
        window.set_report_browser(html);
    }
    if window.get_report_kind() != kind.as_str() {
        window.set_report_kind(kind.clone().into());
    }
    LAST_REPORT.with(|r| *r.borrow_mut() = Some(fingerprint));
    crate::artifact_panel::show_report(
        app,
        window,
        &id,
        &title,
        &summary,
        &kind,
        html,
        html,
        link_count,
        blocks_model,
        &raw_source,
    );
}

/// False when the viewer cannot show the artifact's body yet: a summary
/// row's form or report still being read (it says so), or deleted on the
/// Host (the viewer closes; the engine said why).
fn report_body_in(app: &App, window: &AppWindow, id: &str) -> bool {
    use clarp_engine::Hydration;
    let state = app.engine.borrow().artifact_hydration(id);
    if state == Hydration::Gone {
        commands::close_overlay(app, window);
        return false;
    }
    let row = app.engine.borrow().update_artifacts().iter().find(|a| a.get("artifact_id").and_then(Value::as_str) == Some(id)).cloned();
    let Some(row) = row else { return true };
    let missing_form = row.get("type").and_then(Value::as_str) == Some("html_form") && row.get("content").is_none() && row.get("content_omitted").is_some();
    let missing_plan = clarp_core::artifact_summary::plan_marker(&row).is_some() && clarp_core::artifact_summary::plan_object(&row).is_none();
    if !missing_form && !missing_plan {
        return true;
    }
    let said = match state {
        // i18n: artifact card status: its full content did not load; {} is why
        Hydration::Failed(why) => tr!("Not loaded: {}", why),
        // i18n: artifacts gallery footer while it loads
        _ => tr!("Loading…"),
    };
    let title = row.get("title").and_then(Value::as_str).unwrap_or_default();
    let kind = if missing_plan { "PLAN" } else { "REPORT" };
    LAST_REPORT.with(|r| *r.borrow_mut() = None);
    crate::model_sync::clear_model_rc(&window.get_report_blocks(), |m| window.set_report_blocks(m));
    let empty_blocks = ModelRc::default();
    window.set_report_title(title.into());
    window.set_report_summary(said.clone().into());
    window.set_report_html(false);
    window.set_report_browser(false);
    window.set_report_links(0);
    REPORT_LINKS.with(|l| l.borrow_mut().clear());
    crate::artifact_panel::show_report(app, window, id, title, &said, kind, false, false, 0, empty_blocks, "");
    false
}

/// Sanitized report HTML as Markdown, which Slint can draw: headings,
/// paragraphs, lists, emphasis, code and links survive; scripts, styles and
/// everything else become plain text.
pub fn html_markdown(html: &str) -> String {
    fn attribute(tag: &str, name: &str) -> String {
        let lower = tag.to_ascii_lowercase();
        let Some(at) = lower.find(&format!("{name}=")) else { return String::new() };
        let value = tag[at + name.len() + 1..].trim_start();
        match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or_default().to_owned(),
            _ => value.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or_default().to_owned(),
        }
    }
    fn decode(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('&') {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            let end = tail.find(';').filter(|&e| e <= 10);
            let entity = end.map(|e| &tail[1..e]).unwrap_or_default();
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ => entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            match (decoded, end) {
                (Some(c), Some(e)) => {
                    out.push(c);
                    rest = &tail[e + 1..];
                }
                _ => {
                    out.push('&');
                    rest = &tail[1..];
                }
            }
        }
        out + rest
    }
    let mut out = String::new();
    let mut rest = html;
    let mut skip: Option<String> = None;
    let mut pre = false;
    let mut links: Vec<String> = Vec::new();
    loop {
        let (text, next) = match rest.find('<') {
            Some(at) => (&rest[..at], Some(at)),
            None => (rest, None),
        };
        if skip.is_none() {
            let text = decode(text);
            if pre {
                out.push_str(&text);
            } else {
                let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !collapsed.is_empty() {
                    if text.starts_with(char::is_whitespace) && !out.ends_with(char::is_whitespace) {
                        out.push(' ');
                    }
                    out.push_str(&collapsed);
                    if text.ends_with(char::is_whitespace) {
                        out.push(' ');
                    }
                }
            }
        }
        let Some(at) = next else { break };
        let tail = &rest[at..];
        if let Some(comment) = tail.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |e| &comment[e + 3..]);
            continue;
        }
        let Some(end) = tail.find('>') else { break };
        let tag = &tail[1..end];
        rest = &tail[end + 1..];
        let closing = tag.starts_with('/');
        let name = tag.trim_start_matches('/').split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or_default().to_ascii_lowercase();
        if let Some(skipped) = &skip {
            if closing && name == *skipped {
                skip = None;
            }
            continue;
        }
        match name.as_str() {
            "script" | "style" | "head" | "title" | "template" if !closing => skip = Some(name),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                out.push_str("\n\n");
                if !closing {
                    let level = name[1..].parse::<usize>().unwrap_or(1);
                    out.push_str(&"#".repeat(level));
                    out.push(' ');
                }
            }
            "pre" => {
                pre = !closing;
                out.push_str(if closing { "\n```\n\n" } else { "\n\n```\n" });
            }
            "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "table" | "ul" | "ol" | "blockquote" | "hr" => out.push_str("\n\n"),
            "br" | "tr" => out.push('\n'),
            "li" if !closing => out.push_str("\n- "),
            "td" | "th" if !closing => out.push(' '),
            "strong" | "b" => out.push_str("**"),
            "em" | "i" => out.push('*'),
            "code" if !pre => out.push('`'),
            "a" if !closing => {
                let href = attribute(tag, "href");
                if !href.is_empty() {
                    out.push('[');
                }
                links.push(href);
            }
            "a" => {
                if let Some(href) = links.pop().filter(|h| !h.is_empty()) {
                    out.push_str(&format!("]({href})"));
                }
            }
            _ => {}
        }
    }
    // Tidy the lines: no trailing spaces, at most one blank line in a row.
    let mut tidy = String::new();
    let mut blank = true;
    let mut fenced = false;
    for line in out.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        let line = if fenced { line.trim_end() } else { line.trim() };
        if line.is_empty() {
            if !blank {
                tidy.push('\n');
            }
            blank = true;
            continue;
        }
        blank = false;
        tidy.push_str(line);
        tidy.push('\n');
    }
    tidy.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::{html_markdown, report_cache_key, text, updates_listed};
    use serde_json::json;

    #[test]
    fn ci_runs_never_reach_the_updates_list() {
        let values = vec![
            json!({"artifact_id": "doc", "type": "document"}),
            json!({"artifact_id": "ci", "type": "workflow_run", "status": "completed", "conclusion": "failure"}),
            json!({"artifact_id": "page", "type": "html_report"}),
        ];
        let listed: Vec<String> = updates_listed(&values).map(|a| text(a, "artifact_id")).collect();
        assert_eq!(listed, ["doc", "page"]);
    }

    #[test]
    fn report_html_reads_as_markdown() {
        let html = "<!doctype html><html><head><title>T</title><style>h1{}</style></head><body>\
            <h1>Page</h1><p>Some <b>bold</b> &amp; <a href=\"https://example.com\">a link</a>.</p>\
            <!-- note --><ul><li>one</li><li>two</li></ul><script>alert(1)</script><pre>a  b\n c</pre><img src=\"\"></body></html>";
        assert_eq!(html_markdown(html), "# Page\n\nSome **bold** & [a link](https://example.com).\n\n- one\n- two\n\n```\na  b\n c\n```");
    }

    #[test]
    fn report_cache_key_distinguishes_id_mode_and_body() {
        let k1 = report_cache_key("a1", false, "# Title\nbody");
        let k2 = report_cache_key("a1", false, "# Title\nbody");
        assert_eq!(k1, k2);
        assert_ne!(k1, report_cache_key("a2", false, "# Title\nbody"));
        assert_ne!(k1, report_cache_key("a1", true, "# Title\nbody"));
        assert_ne!(k1, report_cache_key("a1", false, "# Title\nupdated"));
    }
}
