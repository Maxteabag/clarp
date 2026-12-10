//! Pure headless presenter for Native & HTML Dashboards projection, formatting,
//! and loopback JS bridge injection.

use clarp_core::dashboards::{
    self, DashboardKind, NativeDashboardAction, NativeDashboardBlock, NativeDashboardSpec,
};

use crate::ports::DashboardsDataPort;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashMetricTileVm {
    pub label: String,
    pub value: String,
    pub delta: String,
    pub tone: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DashProgressRowVm {
    pub label: String,
    pub detail: String,
    pub ratio: f32,
    pub percent_label: String,
    pub tone: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DashChartBarVm {
    pub label: String,
    pub value_label: String,
    pub ratio: f32,
    pub tone: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashListRowVm {
    pub title: String,
    pub subtitle: String,
    pub value: String,
    pub badge: String,
    pub tone: String,
    pub action_index: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashPillItemVm {
    pub label: String,
    pub tone: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashActionButtonVm {
    pub label: String,
    pub style: String,
    pub action_index: i32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DashBlockVm {
    pub kind: String,
    pub title: String,
    pub subtitle: String,
    pub body: String,
    pub tone: String,
    pub columns: i32,
    pub metrics: Vec<DashMetricTileVm>,
    pub progress: Vec<DashProgressRowVm>,
    pub bars: Vec<DashChartBarVm>,
    pub rows: Vec<DashListRowVm>,
    pub pills: Vec<DashPillItemVm>,
    pub actions: Vec<DashActionButtonVm>,
    pub table_headers: Vec<String>,
    pub table_rows: Vec<Vec<String>>,
}

impl DashBlockVm {
    pub fn empty(kind: &str) -> Self {
        Self {
            kind: kind.to_owned(),
            tone: "muted".to_owned(),
            columns: 2,
            ..Self::default()
        }
    }
}

pub fn format_refresh_label(secs: u64) -> String {
    if secs < 5 {
        String::new()
    } else if secs < 60 {
        format!("Every {secs}s")
    } else if secs.is_multiple_of(60) {
        format!("Every {}m", secs / 60)
    } else {
        format!("Every {secs}s")
    }
}

pub fn format_number(val: f64) -> String {
    if !val.is_finite() {
        return "0".to_owned();
    }
    if (val - val.round()).abs() < 1e-6 {
        format!("{}", val.round() as i64)
    } else {
        format!("{val:.1}")
    }
}

/// Projects a [`NativeDashboardSpec`] into toolkit-free [`DashBlockVm`] blocks
/// and an indexed action table.
pub fn project_native_blocks(
    spec: &NativeDashboardSpec,
) -> (Vec<DashBlockVm>, Vec<NativeDashboardAction>) {
    let mut out = Vec::new();
    let mut actions = Vec::new();

    for section in &spec.sections {
        if !section.title.is_empty() || !section.subtitle.is_empty() {
            let mut b = DashBlockVm::empty("section-header");
            b.title = section.title.to_uppercase();
            b.subtitle = section.subtitle.clone();
            out.push(b);
        }
        for block in &section.blocks {
            match block {
                NativeDashboardBlock::Metrics { columns, items } => {
                    let cols = (*columns).clamp(1, 3) as usize;
                    for chunk in items.chunks(cols) {
                        let mut b = DashBlockVm::empty("metrics");
                        b.columns = cols as i32;
                        b.metrics = chunk
                            .iter()
                            .map(|m| DashMetricTileVm {
                                label: m.label.clone(),
                                value: m.value.clone(),
                                delta: m.delta.clone(),
                                tone: m.tone.as_str().to_owned(),
                            })
                            .collect();
                        out.push(b);
                    }
                }
                NativeDashboardBlock::Progress { items } => {
                    let mut b = DashBlockVm::empty("progress");
                    b.progress = items
                        .iter()
                        .map(|p| {
                            let r = p.ratio();
                            DashProgressRowVm {
                                label: p.label.clone(),
                                detail: p.detail.clone(),
                                ratio: r as f32,
                                percent_label: format!("{}%", (r * 100.0).round() as i32),
                                tone: p.tone.as_str().to_owned(),
                            }
                        })
                        .collect();
                    out.push(b);
                }
                NativeDashboardBlock::Chart { title, items, .. } => {
                    let max_val = items
                        .iter()
                        .map(|c| c.value.abs())
                        .fold(0.0_f64, f64::max)
                        .max(1e-9);
                    let mut b = DashBlockVm::empty("chart");
                    b.title = title.clone();
                    b.bars = items
                        .iter()
                        .map(|c| DashChartBarVm {
                            label: c.label.clone(),
                            value_label: format_number(c.value),
                            ratio: (c.value.max(0.0) / max_val).clamp(0.0, 1.0) as f32,
                            tone: c.tone.as_str().to_owned(),
                        })
                        .collect();
                    out.push(b);
                }
                NativeDashboardBlock::List { items } => {
                    let mut b = DashBlockVm::empty("list");
                    b.rows = items
                        .iter()
                        .map(|item| {
                            let action_index = if let Some(act) = &item.action {
                                let idx = actions.len() as i32;
                                actions.push(act.clone());
                                idx
                            } else {
                                -1
                            };
                            DashListRowVm {
                                title: item.title.clone(),
                                subtitle: item.subtitle.clone(),
                                value: item.value.clone(),
                                badge: item.badge.clone(),
                                tone: item.tone.as_str().to_owned(),
                                action_index,
                            }
                        })
                        .collect();
                    out.push(b);
                }
                NativeDashboardBlock::Pills { items } => {
                    let mut b = DashBlockVm::empty("pills");
                    b.pills = items
                        .iter()
                        .map(|p| DashPillItemVm {
                            label: p.label.clone(),
                            tone: p.tone.as_str().to_owned(),
                        })
                        .collect();
                    out.push(b);
                }
                NativeDashboardBlock::Actions { items } => {
                    let mut b = DashBlockVm::empty("actions");
                    b.actions = items
                        .iter()
                        .map(|a| {
                            let idx = actions.len() as i32;
                            actions.push(a.action.clone());
                            DashActionButtonVm {
                                label: a.label.clone(),
                                style: a.style.clone(),
                                action_index: idx,
                            }
                        })
                        .collect();
                    out.push(b);
                }
                NativeDashboardBlock::Table { headers, rows } => {
                    let mut b = DashBlockVm::empty("table");
                    b.table_headers = headers.clone();
                    b.table_rows = rows.clone();
                    out.push(b);
                }
                NativeDashboardBlock::Card {
                    title, body, tone, ..
                } => {
                    let mut b = DashBlockVm::empty("card");
                    b.title = title.clone();
                    b.body = body.clone();
                    b.tone = tone.as_str().to_owned();
                    out.push(b);
                }
                NativeDashboardBlock::Divider => {
                    out.push(DashBlockVm::empty("divider"));
                }
            }
        }
    }

    (out, actions)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardListItemVm {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: String,
    pub kind_label: String,
    pub has_command: bool,
    pub refresh_label: String,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DashboardSurfaceVm {
    pub dashboards: Vec<DashboardListItemVm>,
    pub selected_id: String,
    pub loading: bool,
    pub detail_loading: bool,
    pub action_running: bool,
    pub error: String,
    pub toast: String,
    pub dir_hint: String,
    pub confirm_delete: bool,
    pub active_title: String,
    pub active_subtitle: String,
    pub active_kind: String,
    pub active_has_header: bool,
    pub active_badge: String,
    pub active_badge_tone: String,
    pub active_has_command: bool,
    pub active_refresh_label: String,
    pub active_error: String,
    pub html_has_content: bool,
    pub html_preview: String,
    pub html_length_label: String,
    pub blocks: Vec<DashBlockVm>,
    pub actions: Vec<NativeDashboardAction>,
    pub auto_refresh_id: String,
    pub auto_refresh_sec: u64,
}

pub fn format_html_length(bytes: usize) -> String {
    format!("{:.1} KB", bytes as f64 / 1024.0)
}

/// Projects the full Dashboards surface state from a [`DashboardsDataPort`].
pub fn project_surface(
    port: &dyn DashboardsDataPort,
    confirm_delete: bool,
) -> DashboardSurfaceVm {
    let selected_id = port.selected_dashboard_id().to_owned();
    let list_rows: Vec<DashboardListItemVm> = port
        .dashboards()
        .iter()
        .map(|d| DashboardListItemVm {
            id: d.id.clone(),
            title: d.title.clone(),
            subtitle: d.subtitle.clone(),
            kind: d.kind.as_str().to_owned(),
            kind_label: d.kind.label().to_owned(),
            has_command: d.has_command,
            refresh_label: format_refresh_label(d.refresh_interval_sec),
            selected: d.id == selected_id,
        })
        .collect();

    if let Some(active) = port.active_dashboard() {
        let header = active.spec.as_ref().and_then(|s| s.header.as_ref());
        let active_title = header
            .filter(|h| !h.title.is_empty())
            .map(|h| h.title.as_str())
            .unwrap_or(&active.summary.title)
            .to_owned();
        let active_subtitle = header
            .filter(|h| !h.subtitle.is_empty())
            .map(|h| h.subtitle.as_str())
            .unwrap_or(&active.summary.subtitle)
            .to_owned();

        let (html_has_content, html_preview, html_length_label, blocks, actions) =
            if active.summary.kind == DashboardKind::Html {
                if let Some(html) = active.html.as_deref() {
                    (
                        true,
                        dashboards::html_text_preview(html, 600),
                        format_html_length(html.len()),
                        Vec::new(),
                        Vec::new(),
                    )
                } else {
                    (false, String::new(), String::new(), Vec::new(), Vec::new())
                }
            } else if let Some(spec) = &active.spec {
                let (blocks, actions) = project_native_blocks(spec);
                (false, String::new(), String::new(), blocks, actions)
            } else {
                (false, String::new(), String::new(), Vec::new(), Vec::new())
            };

        DashboardSurfaceVm {
            dashboards: list_rows,
            auto_refresh_id: selected_id.clone(),
            auto_refresh_sec: active.summary.refresh_interval_sec,
            selected_id,
            loading: port.dashboards_loading(),
            detail_loading: port.dashboard_detail_loading(),
            action_running: port.dashboard_action_running(),
            error: port.dashboards_error().to_owned(),
            toast: port.dashboards_toast().to_owned(),
            dir_hint: port.dashboards_dir().to_owned(),
            confirm_delete,
            active_title,
            active_subtitle,
            active_kind: active.summary.kind.as_str().to_owned(),
            active_has_header: header.is_some(),
            active_badge: header.map_or("", |h| h.badge.as_str()).to_owned(),
            active_badge_tone: header.map_or("muted", |h| h.badge_tone.as_str()).to_owned(),
            active_has_command: active.summary.has_command,
            active_refresh_label: format_refresh_label(active.summary.refresh_interval_sec),
            active_error: active.error.clone().unwrap_or_default(),
            html_has_content,
            html_preview,
            html_length_label,
            blocks,
            actions,
        }
    } else {
        let fallback = port.dashboards().iter().find(|d| d.id == selected_id);
        DashboardSurfaceVm {
            dashboards: list_rows,
            selected_id,
            loading: port.dashboards_loading(),
            detail_loading: port.dashboard_detail_loading(),
            action_running: port.dashboard_action_running(),
            error: port.dashboards_error().to_owned(),
            toast: port.dashboards_toast().to_owned(),
            dir_hint: port.dashboards_dir().to_owned(),
            confirm_delete,
            active_title: fallback.map_or("", |d| d.title.as_str()).to_owned(),
            active_subtitle: fallback.map_or("", |d| d.subtitle.as_str()).to_owned(),
            active_kind: fallback.map_or("native", |d| d.kind.as_str()).to_owned(),
            active_has_header: false,
            active_badge: String::new(),
            active_badge_tone: "muted".to_owned(),
            active_has_command: fallback.is_some_and(|d| d.has_command),
            active_refresh_label: String::new(),
            active_error: String::new(),
            html_has_content: false,
            html_preview: String::new(),
            html_length_label: String::new(),
            blocks: Vec::new(),
            actions: Vec::new(),
            auto_refresh_id: String::new(),
            auto_refresh_sec: 0,
        }
    }
}

/// Strict Content-Security-Policy for served HTML dashboards on the desktop loopback bridge.
// ui-text: allow (HTTP Content-Security-Policy header value, not drawn UI text)
pub const DASHBOARD_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'self'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Validates loopback `Host` header against DNS rebinding for served HTML dashboards.
/// Missing or mismatched `Host` headers are rejected.
pub fn is_allowed_loopback_host(host: Option<&str>, port: u16) -> bool {
    host.is_some_and(|h| h == format!("127.0.0.1:{port}"))
}

/// Validates `Origin` header on state-changing `POST` requests to the loopback dashboard bridge.
pub fn is_allowed_loopback_origin(origin: Option<&str>, port: u16) -> bool {
    origin.is_some_and(|o| o == format!("http://127.0.0.1:{port}"))
}

/// Validates `Content-Type` header on `POST` requests to the loopback dashboard bridge.
pub fn is_json_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else { return false };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

/// Validates the per-dashboard bridge token header on `POST` requests.
pub fn is_valid_bridge_token(header: Option<&str>, expected: &str) -> bool {
    !expected.is_empty() && header.is_some_and(|h| h == expected)
}

/// Injects the `window.clarpDashboard` JS bridge script into a served HTML page.
pub fn inject_bridge_script(html: &str, token: &str) -> String {
    let script = format!(
        // ui-text: allow (injected dashboard JS bridge script, not drawn UI text)
        r#"<script>
(function(){{
  const base = "/dashboard/{token}";
  const bridgeToken = "{token}";
  async function post(ep, body) {{
    const res = await fetch(base + ep, {{
      method: "POST",
      headers: {{
        "Content-Type": "application/json",
        "X-Pod-Dashboard-Token": bridgeToken
      }},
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

#[cfg(test)]
mod tests {
    use super::*;
    use clarp_core::dashboards::{
        DashboardDetail, DashboardSummary, DashboardTone, NativeDashboardHeader,
        NativeDashboardSection,
    };

    struct FakeDashboardsPort {
        list: Vec<DashboardSummary>,
        selected: String,
        active: Option<DashboardDetail>,
        error: String,
        toast: String,
    }

    impl DashboardsDataPort for FakeDashboardsPort {
        fn dashboards(&self) -> &[DashboardSummary] { &self.list }
        fn selected_dashboard_id(&self) -> &str { &self.selected }
        fn active_dashboard(&self) -> Option<&DashboardDetail> { self.active.as_ref() }
        fn dashboards_loading(&self) -> bool { false }
        fn dashboard_detail_loading(&self) -> bool { false }
        fn dashboard_action_running(&self) -> bool { false }
        fn dashboards_error(&self) -> &str { &self.error }
        fn dashboards_toast(&self) -> &str { &self.toast }
        fn dashboards_dir(&self) -> &str { "~/.clarp/dashboards" }
    }

    fn summary(id: &str, kind: DashboardKind, refresh: u64) -> DashboardSummary {
        DashboardSummary {
            id: id.into(),
            title: format!("Title {id}"),
            subtitle: "Sub".into(),
            kind,
            has_command: true,
            refresh_interval_sec: refresh,
            ..DashboardSummary::default()
        }
    }

    #[test]
    fn format_refresh_label_and_number_handle_edge_values() {
        assert_eq!(format_refresh_label(0), "");
        assert_eq!(format_refresh_label(4), "");
        assert_eq!(format_refresh_label(15), "Every 15s");
        assert_eq!(format_refresh_label(120), "Every 2m");
        assert_eq!(format_refresh_label(90), "Every 90s");
        assert_eq!(format_number(42.0), "42");
        assert_eq!(format_number(3.25), "3.2");
        assert_eq!(format_number(f64::NAN), "0");
    }

    #[test]
    fn project_surface_prefers_native_header_and_projects_blocks() {
        let sum = summary("ops", DashboardKind::Native, 60);
        let detail = DashboardDetail {
            summary: sum.clone(),
            spec: Some(NativeDashboardSpec {
                header: Some(NativeDashboardHeader {
                    title: "Live Ops".into(),
                    subtitle: "Cluster".into(),
                    badge: "OK".into(),
                    badge_tone: DashboardTone::Good,
                }),
                sections: vec![NativeDashboardSection {
                    title: "Health".into(),
                    subtitle: String::new(),
                    blocks: vec![NativeDashboardBlock::Divider],
                }],
            }),
            ..DashboardDetail::default()
        };
        let port = FakeDashboardsPort {
            list: vec![sum],
            selected: "ops".into(),
            active: Some(detail),
            error: String::new(),
            toast: "Refreshed".into(),
        };
        let vm = project_surface(&port, true);
        assert_eq!(vm.active_title, "Live Ops");
        assert_eq!(vm.active_badge, "OK");
        assert_eq!(vm.active_refresh_label, "Every 1m");
        assert_eq!(vm.blocks.len(), 2);
        assert!(vm.confirm_delete);
        assert_eq!(vm.auto_refresh_sec, 60);
    }

    #[test]
    fn project_surface_handles_html_and_unloaded_fallback() {
        let sum = summary("web", DashboardKind::Html, 30);
        let port = FakeDashboardsPort {
            list: vec![sum.clone()],
            selected: "web".into(),
            active: Some(DashboardDetail {
                summary: sum.clone(),
                html: Some("<html><body><h1>Hello</h1></body></html>".into()),
                ..DashboardDetail::default()
            }),
            error: String::new(),
            toast: String::new(),
        };
        let vm = project_surface(&port, false);
        assert!(vm.html_has_content);
        assert!(vm.html_preview.contains("Hello"));
        assert!(vm.html_length_label.ends_with("KB"));

        let empty_port = FakeDashboardsPort {
            list: vec![sum],
            selected: "web".into(),
            active: None,
            error: String::new(),
            toast: String::new(),
        };
        let fb = project_surface(&empty_port, false);
        assert_eq!(fb.active_title, "Title web");
        assert_eq!(fb.active_kind, "html");
        assert_eq!(fb.auto_refresh_sec, 0);
    }

    #[test]
    fn loopback_host_validation_and_bridge_injection_work() {
        assert!(!is_allowed_loopback_host(None, 8123), "missing Host must be rejected");
        assert!(is_allowed_loopback_host(Some("127.0.0.1:8123"), 8123));
        assert!(!is_allowed_loopback_host(Some("127.0.0.1:9999"), 8123));
        assert!(!is_allowed_loopback_host(Some("localhost:8123"), 8123));
        assert!(!is_allowed_loopback_host(Some("evil.example:8123"), 8123));

        assert!(!is_allowed_loopback_origin(None, 8123));
        assert!(is_allowed_loopback_origin(Some("http://127.0.0.1:8123"), 8123));
        assert!(!is_allowed_loopback_origin(Some("http://127.0.0.1:9999"), 8123));
        assert!(!is_allowed_loopback_origin(Some("https://evil.example"), 8123));

        assert!(is_json_content_type(Some("application/json")));
        assert!(is_json_content_type(Some("application/json; charset=utf-8")));
        assert!(!is_json_content_type(Some("text/plain")));
        assert!(!is_json_content_type(None));

        assert!(is_valid_bridge_token(Some("tok1"), "tok1"));
        assert!(!is_valid_bridge_token(Some("tok2"), "tok1"));
        assert!(!is_valid_bridge_token(None, "tok1"));
        assert!(!is_valid_bridge_token(Some(""), ""));

        assert!(DASHBOARD_CSP.contains("default-src 'none'"));
        assert!(DASHBOARD_CSP.contains("frame-src 'none'"));
        assert!(DASHBOARD_CSP.contains("object-src 'none'"));
        assert!(DASHBOARD_CSP.contains("base-uri 'none'"));
        assert!(DASHBOARD_CSP.contains("form-action 'none'"));

        let injected = inject_bridge_script("<html><HEAD><title>T</title></HEAD></html>", "tok1");
        assert!(injected.contains("/dashboard/tok1"));
        assert!(injected.contains("X-Pod-Dashboard-Token"));
        assert!(injected.find("<script>").unwrap() > injected.find("<HEAD>").unwrap());
    }
}
