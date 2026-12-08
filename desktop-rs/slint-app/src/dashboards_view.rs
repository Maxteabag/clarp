//! Custom Host Dashboards surface (`dashboards.slint`): sidebar picker for all
//! Host dashboards, native Slint rendering of JSON `render_spec` dashboards
//! (KPI metrics, progress bars, bar charts, list/KV rows, pills, action buttons,
//! tables, cards, dividers), live refresh, auto-refresh timer, and loopback
//! interactive HTML dashboard serving with the `window.clarpDashboard` bridge.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use clarp_core::dashboards::{
    self, DashboardKind, NativeDashboardAction, NativeDashboardBlock, NativeDashboardSpec,
};
use clarp_engine::Change;
use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    App, AppWindow, DashActionButton, DashBlockView, DashChartBar, DashListRow, DashMetricTile,
    DashPillItem, DashProgressRow, DashTableRow, DashboardListItem, DashboardsBridge, model_sync,
    pump_now,
};

thread_local! {
    /// Interactive actions indexed by `action_index` from the active native dashboard.
    static ACTIONS: RefCell<Vec<NativeDashboardAction>> = const { RefCell::new(Vec::new()) };
    /// Inline delete confirmation state for the currently selected dashboard.
    static CONFIRM_DELETE: Cell<bool> = const { Cell::new(false) };
    /// Active auto-refresh timer (when `refresh_interval_sec >= 5`).
    static AUTO_REFRESH: RefCell<Option<(String, u64, slint::Timer)>> = const { RefCell::new(None) };
}

fn format_refresh_label(secs: u64) -> String {
    if secs < 5 {
        String::new()
    } else if secs < 60 {
        format!("Every {secs}s")
    } else if secs % 60 == 0 {
        format!("Every {}m", secs / 60)
    } else {
        format!("Every {secs}s")
    }
}

fn format_number(val: f64) -> String {
    if !val.is_finite() {
        return "0".to_owned();
    }
    if (val - val.round()).abs() < 1e-6 {
        format!("{}", val.round() as i64)
    } else {
        format!("{val:.1}")
    }
}

fn empty_block(kind: &str) -> DashBlockView {
    DashBlockView {
        kind: kind.into(),
        title: SharedString::new(),
        subtitle: SharedString::new(),
        body: SharedString::new(),
        tone: "muted".into(),
        columns: 2,
        metrics: ModelRc::default(),
        progress: ModelRc::default(),
        bars: ModelRc::default(),
        rows: ModelRc::default(),
        pills: ModelRc::default(),
        actions: ModelRc::default(),
        table_headers: ModelRc::default(),
        table_rows: ModelRc::default(),
    }
}

fn build_native_blocks(
    spec: &NativeDashboardSpec,
) -> (Vec<DashBlockView>, Vec<NativeDashboardAction>) {
    let mut out = Vec::new();
    let mut actions = Vec::new();

    for section in &spec.sections {
        if !section.title.is_empty() || !section.subtitle.is_empty() {
            let mut b = empty_block("section-header");
            b.title = section.title.to_uppercase().into();
            b.subtitle = section.subtitle.clone().into();
            out.push(b);
        }
        for block in &section.blocks {
            match block {
                NativeDashboardBlock::Metrics { columns, items } => {
                    let cols = (*columns).clamp(1, 3) as usize;
                    for chunk in items.chunks(cols) {
                        let mut b = empty_block("metrics");
                        b.columns = cols as i32;
                        let tiles: Vec<DashMetricTile> = chunk
                            .iter()
                            .map(|m| DashMetricTile {
                                label: m.label.clone().into(),
                                value: m.value.clone().into(),
                                delta: m.delta.clone().into(),
                                tone: m.tone.as_str().into(),
                            })
                            .collect();
                        b.metrics = ModelRc::new(VecModel::from(tiles));
                        out.push(b);
                    }
                }
                NativeDashboardBlock::Progress { items } => {
                    let mut b = empty_block("progress");
                    let rows: Vec<DashProgressRow> = items
                        .iter()
                        .map(|p| {
                            let r = p.ratio();
                            DashProgressRow {
                                label: p.label.clone().into(),
                                detail: p.detail.clone().into(),
                                ratio: r as f32,
                                percent_label: format!("{}%", (r * 100.0).round() as i32).into(),
                                tone: p.tone.as_str().into(),
                            }
                        })
                        .collect();
                    b.progress = ModelRc::new(VecModel::from(rows));
                    out.push(b);
                }
                NativeDashboardBlock::Chart { title, items, .. } => {
                    let max_val = items
                        .iter()
                        .map(|c| c.value.abs())
                        .fold(0.0_f64, f64::max)
                        .max(1e-9);
                    let mut b = empty_block("chart");
                    b.title = title.clone().into();
                    let bars: Vec<DashChartBar> = items
                        .iter()
                        .map(|c| DashChartBar {
                            label: c.label.clone().into(),
                            value_label: format_number(c.value).into(),
                            ratio: (c.value.max(0.0) / max_val).clamp(0.0, 1.0) as f32,
                            tone: c.tone.as_str().into(),
                        })
                        .collect();
                    b.bars = ModelRc::new(VecModel::from(bars));
                    out.push(b);
                }
                NativeDashboardBlock::List { items } => {
                    let mut b = empty_block("list");
                    let rows: Vec<DashListRow> = items
                        .iter()
                        .map(|item| {
                            let action_index = if let Some(act) = &item.action {
                                let idx = actions.len() as i32;
                                actions.push(act.clone());
                                idx
                            } else {
                                -1
                            };
                            DashListRow {
                                title: item.title.clone().into(),
                                subtitle: item.subtitle.clone().into(),
                                value: item.value.clone().into(),
                                badge: item.badge.clone().into(),
                                tone: item.tone.as_str().into(),
                                action_index,
                            }
                        })
                        .collect();
                    b.rows = ModelRc::new(VecModel::from(rows));
                    out.push(b);
                }
                NativeDashboardBlock::Pills { items } => {
                    let mut b = empty_block("pills");
                    let pills: Vec<DashPillItem> = items
                        .iter()
                        .map(|p| DashPillItem {
                            label: p.label.clone().into(),
                            tone: p.tone.as_str().into(),
                        })
                        .collect();
                    b.pills = ModelRc::new(VecModel::from(pills));
                    out.push(b);
                }
                NativeDashboardBlock::Actions { items } => {
                    let mut b = empty_block("actions");
                    let buttons: Vec<DashActionButton> = items
                        .iter()
                        .map(|a| {
                            let idx = actions.len() as i32;
                            actions.push(a.action.clone());
                            DashActionButton {
                                label: a.label.clone().into(),
                                style: a.style.clone().into(),
                                action_index: idx,
                            }
                        })
                        .collect();
                    b.actions = ModelRc::new(VecModel::from(buttons));
                    out.push(b);
                }
                NativeDashboardBlock::Table { headers, rows } => {
                    let mut b = empty_block("table");
                    let head_vec: Vec<SharedString> =
                        headers.iter().map(|h| SharedString::from(h.as_str())).collect();
                    let row_vec: Vec<DashTableRow> = rows
                        .iter()
                        .map(|r| DashTableRow {
                            cells: ModelRc::new(VecModel::from(
                                r.iter().map(|c| SharedString::from(c.as_str())).collect::<Vec<_>>(),
                            )),
                        })
                        .collect();
                    b.table_headers = ModelRc::new(VecModel::from(head_vec));
                    b.table_rows = ModelRc::new(VecModel::from(row_vec));
                    out.push(b);
                }
                NativeDashboardBlock::Card {
                    title, body, tone, ..
                } => {
                    let mut b = empty_block("card");
                    b.title = title.clone().into();
                    b.body = body.clone().into();
                    b.tone = tone.as_str().into();
                    out.push(b);
                }
                NativeDashboardBlock::Divider => {
                    out.push(empty_block("divider"));
                }
            }
        }
    }

    (out, actions)
}

fn dispatch_native_action(app: &Rc<App>, window: &AppWindow, action: &NativeDashboardAction) {
    match action.kind.as_str() {
        "refresh" => {
            app.engine.borrow_mut().refresh_active_dashboard();
        }
        "open_chat" => {
            if !action.session.is_empty() {
                crate::updates_view::open_chat(app, window, &action.session);
            }
        }
        "send_agent" => {
            if !action.session.is_empty() && !action.text.is_empty() {
                let name = app.engine.borrow().chat_name(&action.session);
                app.engine
                    .borrow_mut()
                    .send_to(&action.session, &action.text, true);
                app.engine
                    .borrow_mut()
                    .set_dashboards_toast(&format!("Sent to {name}"));
            }
        }
        "open_url" => {
            let trimmed = action.url.trim();
            if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
                crate::platform::opener::open(trimmed, false);
            }
        }
        _ => {
            let dash_id = app.engine.borrow().selected_dashboard_id().to_owned();
            let action_id = if action.id.is_empty() {
                action.kind.as_str()
            } else {
                action.id.as_str()
            };
            if !dash_id.is_empty() && !action_id.is_empty() {
                app.engine
                    .borrow_mut()
                    .run_dashboard_action(&dash_id, action_id, action.payload.clone());
            }
        }
    }
    pump_now(app);
}

fn sync_auto_refresh(window: &AppWindow, selected_id: &str, interval_sec: u64) {
    if window.get_surface() != "dashboards" || selected_id.is_empty() || interval_sec < 5 {
        AUTO_REFRESH.with(|t| t.borrow_mut().take());
        return;
    }
    let unchanged = AUTO_REFRESH.with(|t| {
        t.borrow()
            .as_ref()
            .is_some_and(|(id, secs, _)| id == selected_id && *secs == interval_sec)
    });
    if unchanged {
        return;
    }
    let id_owned = selected_id.to_owned();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(interval_sec),
        move || {
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
                return;
            };
            if window.get_surface() != "dashboards" {
                AUTO_REFRESH.with(|t| t.borrow_mut().take());
                return;
            }
            let engine = app.engine.borrow();
            let should = engine.connected()
                && !engine.outage_active()
                && engine.selected_dashboard_id() == id_owned
                && !engine.dashboard_detail_loading();
            drop(engine);
            if should {
                app.engine.borrow_mut().select_dashboard(&id_owned);
                pump_now(&app);
            }
        },
    );
    AUTO_REFRESH.with(|t| *t.borrow_mut() = Some((selected_id.to_owned(), interval_sec, timer)));
}

/// Wires `DashboardsBridge` callbacks once at startup.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<DashboardsBridge>();
    bridge.on_select(|id| {
        CONFIRM_DELETE.with(|c| c.set(false));
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().select_dashboard(&id);
            pump_now(&app);
        }
    });
    bridge.on_refresh_list(|| {
        CONFIRM_DELETE.with(|c| c.set(false));
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().load_dashboards();
            pump_now(&app);
        }
    });
    bridge.on_refresh_active(|| {
        CONFIRM_DELETE.with(|c| c.set(false));
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().refresh_active_dashboard();
            pump_now(&app);
        }
    });
    bridge.on_run_action(|index| {
        let action = ACTIONS.with(|a| {
            usize::try_from(index)
                .ok()
                .and_then(|i| a.borrow().get(i).cloned())
        });
        if let (Some(action), Some(app), Some(window)) = (action, crate::app(), crate::window()) {
            dispatch_native_action(&app, &window, &action);
        }
    });
    bridge.on_open_html_browser(|| {
        if let Some(app) = crate::app() {
            let (id, html) = {
                let engine = app.engine.borrow();
                let Some(active) = engine.active_dashboard() else {
                    return;
                };
                let Some(html) = active.html.clone() else {
                    return;
                };
                (active.summary.id.clone(), html)
            };
            match html_bridge::serve(&id, &html) {
                Ok(url) => crate::platform::opener::open(&url, true),
                Err(why) => {
                    app.engine
                        .borrow_mut()
                        .set_dashboards_toast(&format!("Could not open HTML dashboard: {why}"));
                    pump_now(&app);
                }
            }
        }
    });
    bridge.on_request_delete(|| {
        CONFIRM_DELETE.with(|c| c.set(true));
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            show(&app, &window);
        }
    });
    bridge.on_cancel_delete(|| {
        CONFIRM_DELETE.with(|c| c.set(false));
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            show(&app, &window);
        }
    });
    bridge.on_confirm_delete_active(|| {
        CONFIRM_DELETE.with(|c| c.set(false));
        if let Some(app) = crate::app() {
            let id = app.engine.borrow().selected_dashboard_id().to_owned();
            if !id.is_empty() {
                app.engine.borrow_mut().delete_dashboard(&id);
                pump_now(&app);
            }
        }
    });
    bridge.on_clear_toast(|| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().clear_dashboards_toast();
            pump_now(&app);
        }
    });
}

pub fn clear_if_hidden(window: &AppWindow) {
    if window.get_surface() == "dashboards" {
        return;
    }
    AUTO_REFRESH.with(|t| t.borrow_mut().take());
    CONFIRM_DELETE.with(|c| c.set(false));
    let bridge = window.global::<DashboardsBridge>();
    model_sync::clear_model_rc(&bridge.get_dashboards(), |m| bridge.set_dashboards(m));
    model_sync::clear_model_rc(&bridge.get_blocks(), |m| bridge.set_blocks(m));
}

pub fn show(app: &App, window: &AppWindow) {
    if window.get_surface() != "dashboards" {
        clear_if_hidden(window);
        return;
    }
    let engine = app.engine.borrow();
    let bridge = window.global::<DashboardsBridge>();
    let selected_id = engine.selected_dashboard_id().to_owned();

    let list_rows: Vec<DashboardListItem> = engine
        .dashboards()
        .iter()
        .map(|d| DashboardListItem {
            id: d.id.clone().into(),
            title: d.title.clone().into(),
            subtitle: d.subtitle.clone().into(),
            kind: d.kind.as_str().into(),
            kind_label: d.kind.label().into(),
            has_command: d.has_command,
            refresh_label: format_refresh_label(d.refresh_interval_sec).into(),
            selected: d.id == selected_id,
        })
        .collect();
    model_sync::sync_model_rc(&bridge.get_dashboards(), list_rows, |m| {
        bridge.set_dashboards(m)
    });

    bridge.set_selected_id(selected_id.clone().into());
    bridge.set_loading(engine.dashboards_loading());
    bridge.set_detail_loading(engine.dashboard_detail_loading());
    bridge.set_action_running(engine.dashboard_action_running());
    bridge.set_error(engine.dashboards_error().into());
    bridge.set_toast(engine.dashboards_toast().into());
    bridge.set_dir_hint(engine.dashboards_dir().into());
    bridge.set_confirm_delete(CONFIRM_DELETE.with(Cell::get));

    if let Some(active) = engine.active_dashboard() {
        let header = active.spec.as_ref().and_then(|s| s.header.as_ref());
        let title = header
            .filter(|h| !h.title.is_empty())
            .map(|h| h.title.as_str())
            .unwrap_or(&active.summary.title);
        let subtitle = header
            .filter(|h| !h.subtitle.is_empty())
            .map(|h| h.subtitle.as_str())
            .unwrap_or(&active.summary.subtitle);

        bridge.set_active_title(title.into());
        bridge.set_active_subtitle(subtitle.into());
        bridge.set_active_kind(active.summary.kind.as_str().into());
        bridge.set_active_has_header(header.is_some());
        bridge.set_active_badge(header.map_or("", |h| h.badge.as_str()).into());
        bridge.set_active_badge_tone(
            header
                .map_or("muted", |h| h.badge_tone.as_str())
                .into(),
        );
        bridge.set_active_has_command(active.summary.has_command);
        bridge.set_active_refresh_label(
            format_refresh_label(active.summary.refresh_interval_sec).into(),
        );
        bridge.set_active_error(active.error.as_deref().unwrap_or("").into());

        if active.summary.kind == DashboardKind::Html {
            ACTIONS.with(|a| a.borrow_mut().clear());
            model_sync::clear_model_rc(&bridge.get_blocks(), |m| bridge.set_blocks(m));
            if let Some(html) = active.html.as_deref() {
                let preview = dashboards::html_text_preview(html, 600);
                bridge.set_html_has_content(true);
                bridge.set_html_preview(preview.into());
                bridge.set_html_length_label(format!("{:.1} KB", html.len() as f64 / 1024.0).into());
            } else {
                bridge.set_html_has_content(false);
                bridge.set_html_preview(SharedString::new());
                bridge.set_html_length_label(SharedString::new());
            }
        } else {
            bridge.set_html_has_content(false);
            bridge.set_html_preview(SharedString::new());
            bridge.set_html_length_label(SharedString::new());
            if let Some(spec) = &active.spec {
                let (blocks, actions) = build_native_blocks(spec);
                ACTIONS.with(|a| *a.borrow_mut() = actions);
                model_sync::sync_model_rc(&bridge.get_blocks(), blocks, |m| bridge.set_blocks(m));
            } else {
                ACTIONS.with(|a| a.borrow_mut().clear());
                model_sync::clear_model_rc(&bridge.get_blocks(), |m| bridge.set_blocks(m));
            }
        }
        let refresh_sec = active.summary.refresh_interval_sec;
        drop(engine);
        sync_auto_refresh(window, &selected_id, refresh_sec);
    } else {
        let fallback_summary = engine.dashboards().iter().find(|d| d.id == selected_id);
        bridge.set_active_title(
            fallback_summary
                .map_or("", |d| d.title.as_str())
                .into(),
        );
        bridge.set_active_subtitle(
            fallback_summary
                .map_or("", |d| d.subtitle.as_str())
                .into(),
        );
        bridge.set_active_kind(
            fallback_summary
                .map_or("native", |d| d.kind.as_str())
                .into(),
        );
        bridge.set_active_has_header(false);
        bridge.set_active_badge(SharedString::new());
        bridge.set_active_badge_tone("muted".into());
        bridge.set_active_has_command(fallback_summary.is_some_and(|d| d.has_command));
        bridge.set_active_refresh_label(SharedString::new());
        bridge.set_active_error(SharedString::new());
        bridge.set_html_has_content(false);
        bridge.set_html_preview(SharedString::new());
        bridge.set_html_length_label(SharedString::new());
        ACTIONS.with(|a| a.borrow_mut().clear());
        model_sync::clear_model_rc(&bridge.get_blocks(), |m| bridge.set_blocks(m));
        drop(engine);
        sync_auto_refresh(window, "", 0);
    }
}

pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if changes
        .iter()
        .any(|c| matches!(c, Change::Dashboards | Change::Connection))
    {
        show(app, window);
    }
}

pub fn open(app: &App, window: &AppWindow) {
    CONFIRM_DELETE.with(|c| c.set(false));
    window.set_surface("dashboards".into());
    crate::updates_view::clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::intentions_view::clear_if_hidden(window);
    crate::org_view::clear_if_hidden(window);
    app.engine.borrow_mut().load_dashboards();
    show(app, window);
    crate::motion::sync(app, window);
    window.invoke_focus_dashboards();
}

/// Loopback HTML server for interactive HTML dashboards with the `window.clarpDashboard`
/// JS bridge (`refresh`, `action`, `openChat`, `sendToAgent`, `haptic`). Never exposes
/// the Host auth token to the browser.
mod html_bridge {
    use super::*;

    const MAX_BODY: usize = 512 * 1024;
    const MAX_SERVED_DASHBOARDS: usize = 16;

    struct ServedDashboard {
        id: String,
        html: String,
        last_used: u64,
    }

    fn store() -> &'static Mutex<HashMap<String, ServedDashboard>> {
        static STORE: OnceLock<Mutex<HashMap<String, ServedDashboard>>> = OnceLock::new();
        STORE.get_or_init(Mutex::default)
    }

    fn next_tick() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static CLOCK: AtomicU64 = AtomicU64::new(1);
        CLOCK.fetch_add(1, Ordering::Relaxed)
    }

    fn port() -> Result<u16, String> {
        static PORT: OnceLock<Result<u16, String>> = OnceLock::new();
        PORT.get_or_init(|| {
            let listener = TcpListener::bind("127.0.0.1:0")
                .map_err(|e| format!("cannot bind loopback dashboard server: {e}"))?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            std::thread::Builder::new()
                .name("dashboard-html-server".into())
                .spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let _ = std::thread::Builder::new()
                            .name("dashboard-html-req".into())
                            .spawn(move || handle(stream, port));
                    }
                })
                .map_err(|e| format!("cannot spawn dashboard server: {e}"))?;
            Ok(port)
        })
        .clone()
    }

    pub fn serve(dashboard_id: &str, html: &str) -> Result<String, String> {
        let port = port()?;
        let mut map = store()
            .lock()
            .map_err(|_| "dashboard store poisoned".to_owned())?;
        let token = map
            .iter()
            .find(|(_, d)| d.id == dashboard_id)
            .map(|(t, _)| t.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        if !map.contains_key(&token) && map.len() >= MAX_SERVED_DASHBOARDS {
            if let Some(victim) = map
                .iter()
                .min_by_key(|(_, d)| d.last_used)
                .map(|(k, _)| k.clone())
            {
                map.remove(&victim);
            }
        }
        map.insert(
            token.clone(),
            ServedDashboard {
                id: dashboard_id.to_owned(),
                html: html.to_owned(),
                last_used: next_tick(),
            },
        );
        Ok(format!("http://127.0.0.1:{port}/dashboard/{token}"))
    }

    fn inject_bridge(html: &str, token: &str) -> String {
        let script = format!(
            // ui-text: allow (injected dashboard JS bridge script, not drawn UI text)
            r#"<script>
(function(){{
  const base = "/dashboard/{token}";
  async function post(ep, body) {{
    const res = await fetch(base + ep, {{
      method: "POST",
      headers: {{ "Content-Type": "application/json" }},
      body: JSON.stringify(body || {{}})
    }});
    if (!res.ok) throw new Error("HTTP " + res.status);
    return res.json();
  }}
  window.clarpDashboard = {{
    refresh: () => post("/refresh", {{}}).catch(() => {{}}),
    haptic: () => {{}},
    openChat: (session) => post("/open-chat", {{ session: String(session || "") }}).catch(() => {{}}),
    sendToAgent: (session, text) => post("/send-agent", {{ session: String(session || ""), text: String(text || "") }}).catch(() => {{}}),
    action: (actionId, payload) => post("/action", {{ action: String(actionId || ""), payload: payload || {{}} }})
  }};
}})();
</script>"#
        );
        if let Some(pos) = html.to_ascii_lowercase().find("<head>") {
            let mut out = String::with_capacity(html.len() + script.len());
            out.push_str(&html[..pos + 6]);
            out.push_str(&script);
            out.push_str(&html[pos + 6..]);
            out
        } else {
            format!("{script}{html}")
        }
    }

    fn respond(mut stream: TcpStream, status: &str, content_type: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    }

    fn handle(stream: TcpStream, port: u16) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        let mut headers = HashMap::new();
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        // Reject DNS rebinding attempts.
        let expected_host = format!("127.0.0.1:{port}");
        if let Some(host) = headers.get("host")
            && host != &expected_host
            && host != &format!("localhost:{port}")
        {
            respond(stream, "403 Forbidden", "text/plain", b"Forbidden host");
            return;
        }
        let len: usize = headers
            .get("content-length")
            .and_then(|l| l.parse().ok())
            .unwrap_or(0)
            .min(MAX_BODY);
        let mut body = vec![0u8; len];
        if len > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }
        drop(reader);

        let Some(rest) = path.strip_prefix("/dashboard/") else {
            respond(stream, "404 Not Found", "text/plain", b"Not found");
            return;
        };
        let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
        let entry = store()
            .lock()
            .ok()
            .and_then(|m| m.get(token).map(|d| (d.id.clone(), d.html.clone())));
        let Some((dash_id, html)) = entry else {
            respond(stream, "404 Not Found", "text/plain", b"Unknown dashboard");
            return;
        };

        if method == "GET" && sub.is_empty() {
            let page = inject_bridge(&html, token);
            respond(stream, "200 OK", "text/html; charset=utf-8", page.as_bytes());
            return;
        }
        if method != "POST" {
            respond(stream, "405 Method Not Allowed", "text/plain", b"Method not allowed");
            return;
        }
        let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
        match sub {
            "refresh" => {
                let id = dash_id.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = crate::app() {
                        app.engine.borrow_mut().select_dashboard(&id);
                        pump_now(&app);
                    }
                });
                respond(stream, "200 OK", "application/json", br#"{"ok":true}"#);
            }
            "open-chat" => {
                let session = parsed["session"].as_str().unwrap_or("").to_owned();
                if !session.is_empty() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
                            crate::updates_view::open_chat(&app, &window, &session);
                        }
                    });
                }
                respond(stream, "200 OK", "application/json", br#"{"ok":true}"#);
            }
            "send-agent" => {
                let session = parsed["session"].as_str().unwrap_or("").to_owned();
                let text = parsed["text"].as_str().unwrap_or("").to_owned();
                if !session.is_empty() && !text.is_empty() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = crate::app() {
                            app.engine.borrow_mut().send_to(&session, &text, true);
                            pump_now(&app);
                        }
                    });
                }
                respond(stream, "200 OK", "application/json", br#"{"ok":true}"#);
            }
            "action" => {
                let action = parsed["action"].as_str().unwrap_or("").to_owned();
                let payload = parsed.get("payload").cloned().unwrap_or_else(|| json!({}));
                let id = dash_id.clone();
                let act_copy = action.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = crate::app() {
                        app.engine
                            .borrow_mut()
                            .run_dashboard_action(&id, &act_copy, payload);
                        pump_now(&app);
                    }
                });
                let resp = json!({
                    "ok": true,
                    "action": action,
                    "message": "Action dispatched",
                    "refresh": true,
                });
                respond(
                    stream,
                    "200 OK",
                    "application/json",
                    resp.to_string().as_bytes(),
                );
            }
            _ => respond(stream, "404 Not Found", "text/plain", b"Unknown action"),
        }
    }
}
