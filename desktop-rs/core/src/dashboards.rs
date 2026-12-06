//! Custom Host dashboards (`GET /dashboards`, `GET /dashboards/{id}`,
//! `POST /dashboards/{id}/action`, `DELETE /dashboards/{id}`).
//!
//! Supports both declarative native JSON specs (`kind == "native"`) and custom
//! HTML/CSS/JS dashboards (`kind == "html"`), matching `server-rs/crates/clarp-host/src/dashboards.rs`
//! and the iOS `ServerDashboard` contract.

use serde_json::{Map, Value};

use crate::json::{self, Object};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardKind {
    #[default]
    Native,
    Html,
}

impl DashboardKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "html" | "web" => Self::Html,
            _ => Self::Native,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Html => "html",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Html => "HTML",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardTone {
    #[default]
    Muted,
    Good,
    Warn,
    Bad,
    Accent,
}

impl DashboardTone {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "good" | "success" | "ok" | "green" => Self::Good,
            "warn" | "warning" | "caution" | "amber" => Self::Warn,
            "bad" | "error" | "danger" | "red" => Self::Bad,
            "accent" | "info" | "blue" => Self::Accent,
            _ => Self::Muted,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Muted => "muted",
            Self::Good => "good",
            Self::Warn => "warn",
            Self::Bad => "bad",
            Self::Accent => "accent",
        }
    }
}

/// Summary row returned by `GET /dashboards`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DashboardSummary {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub icon: String,
    pub kind: DashboardKind,
    pub order: i64,
    pub refresh_interval_sec: u64,
    pub updated_at: i64,
    pub has_command: bool,
    pub has_action_command: bool,
}

/// `GET /dashboards` response.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DashboardList {
    pub dashboards: Vec<DashboardSummary>,
    pub dir: String,
}

/// Action attached to a native dashboard button or list row.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NativeDashboardAction {
    pub kind: String,
    pub id: String,
    pub payload: Value,
    pub session: String,
    pub text: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NativeDashboardHeader {
    pub title: String,
    pub subtitle: String,
    pub badge: String,
    pub badge_tone: DashboardTone,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NativeMetric {
    pub label: String,
    pub value: String,
    pub delta: String,
    pub tone: DashboardTone,
    pub icon: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NativeProgress {
    pub label: String,
    pub value: f64,
    pub max: f64,
    pub detail: String,
    pub tone: DashboardTone,
}

impl NativeProgress {
    pub fn ratio(&self) -> f64 {
        let denom = if self.max > 0.0 && self.max.is_finite() {
            self.max
        } else {
            100.0
        };
        let raw = if self.value.is_finite() {
            self.value / denom
        } else {
            0.0
        };
        raw.clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NativeChartPoint {
    pub label: String,
    pub value: f64,
    pub tone: DashboardTone,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NativeListItem {
    pub title: String,
    pub subtitle: String,
    pub value: String,
    pub badge: String,
    pub tone: DashboardTone,
    pub icon: String,
    pub action: Option<NativeDashboardAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NativePill {
    pub label: String,
    pub icon: String,
    pub tone: DashboardTone,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NativeActionItem {
    pub label: String,
    pub icon: String,
    pub style: String,
    pub action: NativeDashboardAction,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NativeDashboardBlock {
    Metrics {
        columns: u8,
        items: Vec<NativeMetric>,
    },
    Progress {
        items: Vec<NativeProgress>,
    },
    Chart {
        title: String,
        style: String,
        items: Vec<NativeChartPoint>,
    },
    List {
        items: Vec<NativeListItem>,
    },
    Pills {
        items: Vec<NativePill>,
    },
    Actions {
        items: Vec<NativeActionItem>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Card {
        title: String,
        body: String,
        icon: String,
        tone: DashboardTone,
    },
    Divider,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NativeDashboardSection {
    pub title: String,
    pub subtitle: String,
    pub blocks: Vec<NativeDashboardBlock>,
}

/// Parsed native JSON dashboard spec (`header` + `sections` / top-level `blocks`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NativeDashboardSpec {
    pub header: Option<NativeDashboardHeader>,
    pub sections: Vec<NativeDashboardSection>,
}

impl NativeDashboardSpec {
    pub fn is_empty(&self) -> bool {
        self.header.is_none() && self.sections.iter().all(|s| s.blocks.is_empty())
    }
}

/// Full dashboard payload returned by `GET /dashboards/{id}`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DashboardDetail {
    pub summary: DashboardSummary,
    pub html: Option<String>,
    pub spec: Option<NativeDashboardSpec>,
    pub error: Option<String>,
    pub command: Option<String>,
    pub action_command: Option<String>,
}

/// Response returned by `POST /dashboards/{id}/action`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DashboardActionResult {
    pub ok: bool,
    pub action: String,
    pub message: String,
    pub stdout: String,
    pub stderr: String,
    pub refresh: bool,
}

fn opt_string(obj: &Object, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn scalar_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn parse_summary_obj(obj: &Object) -> Option<DashboardSummary> {
    let id = json::string(obj, "id");
    if id.is_empty() {
        return None;
    }
    let title = json::string(obj, "title");
    let kind = DashboardKind::parse(&json::string(obj, "kind"));
    let icon = json::string(obj, "icon");
    Some(DashboardSummary {
        id: id.clone(),
        title: if title.is_empty() { id } else { title },
        subtitle: json::string(obj, "subtitle"),
        icon,
        kind,
        order: obj.get("order").and_then(Value::as_i64).unwrap_or(1000),
        refresh_interval_sec: obj
            .get("refresh_interval_sec")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        updated_at: json::integer(obj, "updated_at"),
        has_command: json::truthy(obj.get("has_command")),
        has_action_command: json::truthy(obj.get("has_action_command")),
    })
}

/// Leniently parses `GET /dashboards`.
pub fn parse_list(object: &Object) -> DashboardList {
    let mut dashboards: Vec<DashboardSummary> = object
        .get("dashboards")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter_map(parse_summary_obj)
                .collect()
        })
        .unwrap_or_default();
    dashboards.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
    DashboardList {
        dashboards,
        dir: json::string(object, "dir"),
    }
}

fn parse_action(value: &Value) -> Option<NativeDashboardAction> {
    let obj = value.as_object()?;
    let kind = json::string(obj, "type");
    let id = json::string(obj, "id");
    if kind.is_empty() && id.is_empty() {
        return None;
    }
    let payload = obj
        .get("payload")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    Some(NativeDashboardAction {
        kind: if kind.is_empty() {
            "action".to_owned()
        } else {
            kind.to_ascii_lowercase()
        },
        id,
        payload,
        session: json::string(obj, "session"),
        text: json::string(obj, "text"),
        url: json::string(obj, "url"),
    })
}

fn parse_block(value: &Value) -> Option<NativeDashboardBlock> {
    let obj = value.as_object()?;
    let raw_type = json::string(obj, "type").to_ascii_lowercase();
    let kind = if raw_type.is_empty() {
        "card"
    } else {
        raw_type.as_str()
    };

    match kind {
        "metrics" | "kpi" | "stats" => {
            let items: Vec<NativeMetric> = obj
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .map(|m| NativeMetric {
                            label: json::string(m, "label"),
                            value: scalar_string(m.get("value")),
                            delta: json::string(m, "delta"),
                            tone: DashboardTone::parse(&json::string(m, "tone")),
                            icon: json::string(m, "icon"),
                        })
                        .filter(|m| !m.label.is_empty() || !m.value.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if items.is_empty() {
                return None;
            }
            let default_cols = if items.len() == 3 { 3 } else { 2 };
            let columns = obj
                .get("columns")
                .and_then(Value::as_u64)
                .map(|c| c.clamp(1, 3) as u8)
                .unwrap_or(default_cols);
            Some(NativeDashboardBlock::Metrics { columns, items })
        }
        "progress" | "gauges" => {
            let items: Vec<NativeProgress> = obj
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .map(|p| NativeProgress {
                            label: json::string(p, "label"),
                            value: p.get("value").and_then(Value::as_f64).unwrap_or(0.0),
                            max: p.get("max").and_then(Value::as_f64).unwrap_or(100.0),
                            detail: json::string(p, "detail"),
                            tone: DashboardTone::parse(&json::string(p, "tone")),
                        })
                        .collect()
                })
                .unwrap_or_default();
            (!items.is_empty()).then_some(NativeDashboardBlock::Progress { items })
        }
        "chart" | "bars" | "sparkline" => {
            let items: Vec<NativeChartPoint> = obj
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .map(|c| NativeChartPoint {
                            label: json::string(c, "label"),
                            value: c.get("value").and_then(Value::as_f64).unwrap_or(0.0),
                            tone: DashboardTone::parse(&json::string(c, "tone")),
                        })
                        .collect()
                })
                .unwrap_or_default();
            (!items.is_empty()).then_some(NativeDashboardBlock::Chart {
                title: json::string(obj, "title"),
                style: json::string(obj, "style"),
                items,
            })
        }
        "list" | "rows" | "kv" | "key_value" => {
            let items: Vec<NativeListItem> = obj
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .map(|row| {
                            let title = {
                                let t = json::string(row, "title");
                                if t.is_empty() {
                                    json::string(row, "label")
                                } else {
                                    t
                                }
                            };
                            NativeListItem {
                                title,
                                subtitle: json::string(row, "subtitle"),
                                value: scalar_string(row.get("value")),
                                badge: json::string(row, "badge"),
                                tone: DashboardTone::parse(&json::string(row, "tone")),
                                icon: json::string(row, "icon"),
                                action: row.get("action").and_then(parse_action),
                            }
                        })
                        .filter(|r| !r.title.is_empty() || !r.value.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            (!items.is_empty()).then_some(NativeDashboardBlock::List { items })
        }
        "pills" | "tags" | "status" => {
            let items: Vec<NativePill> = obj
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .map(|p| NativePill {
                            label: json::string(p, "label"),
                            icon: json::string(p, "icon"),
                            tone: DashboardTone::parse(&json::string(p, "tone")),
                        })
                        .filter(|p| !p.label.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            (!items.is_empty()).then_some(NativeDashboardBlock::Pills { items })
        }
        "actions" | "buttons" => {
            let items: Vec<NativeActionItem> = obj
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .filter_map(|a| {
                            let action = a.get("action").and_then(parse_action)?;
                            let label = json::string(a, "label");
                            if label.is_empty() {
                                return None;
                            }
                            let style = json::string(a, "style").to_ascii_lowercase();
                            Some(NativeActionItem {
                                label,
                                icon: json::string(a, "icon"),
                                style: if style.is_empty() {
                                    "secondary".to_owned()
                                } else {
                                    style
                                },
                                action,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            (!items.is_empty()).then_some(NativeDashboardBlock::Actions { items })
        }
        "table" => {
            let headers: Vec<String> = obj
                .get("headers")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| scalar_string(Some(v))).collect())
                .unwrap_or_default();
            let rows: Vec<Vec<String>> = obj
                .get("rows")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_array)
                        .map(|r| r.iter().map(|v| scalar_string(Some(v))).collect())
                        .collect()
                })
                .unwrap_or_default();
            if headers.is_empty() && rows.is_empty() {
                None
            } else {
                Some(NativeDashboardBlock::Table { headers, rows })
            }
        }
        "divider" => Some(NativeDashboardBlock::Divider),
        _ => {
            let title = json::string(obj, "title");
            let body = {
                let b = json::string(obj, "body");
                if b.is_empty() {
                    json::string(obj, "text")
                } else {
                    b
                }
            };
            if title.is_empty() && body.is_empty() {
                None
            } else {
                Some(NativeDashboardBlock::Card {
                    title,
                    body,
                    icon: json::string(obj, "icon"),
                    tone: DashboardTone::parse(&json::string(obj, "tone")),
                })
            }
        }
    }
}

/// Parses a `NativeDashboardSpec` JSON value (also accepting shorthand top-level `blocks`/`sections`).
pub fn parse_native_spec(value: &Value) -> Option<NativeDashboardSpec> {
    let obj = value.as_object()?;
    let header = obj
        .get("header")
        .and_then(Value::as_object)
        .map(|h| NativeDashboardHeader {
            title: json::string(h, "title"),
            subtitle: json::string(h, "subtitle"),
            badge: json::string(h, "badge"),
            badge_tone: DashboardTone::parse(&json::string(h, "badge_tone")),
        });

    let mut sections: Vec<NativeDashboardSection> = Vec::new();
    if let Some(top_blocks) = obj.get("blocks").and_then(Value::as_array) {
        let parsed: Vec<NativeDashboardBlock> = top_blocks.iter().filter_map(parse_block).collect();
        if !parsed.is_empty() {
            sections.push(NativeDashboardSection {
                title: String::new(),
                subtitle: String::new(),
                blocks: parsed,
            });
        }
    }
    if let Some(raw_sections) = obj.get("sections").and_then(Value::as_array) {
        for sec in raw_sections.iter().filter_map(Value::as_object) {
            let blocks: Vec<NativeDashboardBlock> = sec
                .get("blocks")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(parse_block).collect())
                .unwrap_or_default();
            let title = json::string(sec, "title");
            let subtitle = json::string(sec, "subtitle");
            if !title.is_empty() || !blocks.is_empty() {
                sections.push(NativeDashboardSection {
                    title,
                    subtitle,
                    blocks,
                });
            }
        }
    }

    let spec = NativeDashboardSpec { header, sections };
    (!spec.is_empty()).then_some(spec)
}

/// Leniently parses `GET /dashboards/{id}`.
pub fn parse_detail(object: &Object) -> Option<DashboardDetail> {
    let summary = parse_summary_obj(object)?;
    let html = object.get("html").and_then(Value::as_str).map(str::to_owned);
    let spec = object
        .get("spec")
        .and_then(parse_native_spec)
        .or_else(|| object.get("render_spec").and_then(parse_native_spec));
    Some(DashboardDetail {
        summary,
        html,
        spec,
        error: opt_string(object, "error"),
        command: opt_string(object, "command"),
        action_command: opt_string(object, "action_command"),
    })
}

/// Leniently parses `POST /dashboards/{id}/action`.
pub fn parse_action_result(object: &Object) -> DashboardActionResult {
    let ok = object.get("ok").and_then(Value::as_bool).unwrap_or(true);
    let action = json::string(object, "action");
    let stdout = json::string(object, "stdout");
    let stderr = json::string(object, "stderr");
    let message = {
        let m = json::string(object, "message");
        if !m.is_empty() {
            m
        } else if ok && !stdout.is_empty() {
            stdout.clone()
        } else if !ok && !stderr.is_empty() {
            stderr.clone()
        } else {
            String::new()
        }
    };
    DashboardActionResult {
        ok,
        action,
        message,
        stdout,
        stderr,
        refresh: json::truthy(object.get("refresh")),
    }
}

/// Extracts a concise readable text preview from an HTML dashboard document
/// (strips `<script>` and `<style>` blocks and collapses tags/whitespace).
pub fn html_text_preview(html: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(html.len().min(4096));
    let bytes = html.as_bytes();
    let lower = html.to_ascii_lowercase();
    let mut i = 0;
    let mut in_tag = false;
    while i < bytes.len() {
        if !in_tag && lower[i..].starts_with("<script") {
            if let Some(end) = lower[i..].find("</script>") {
                i += end + 9;
                cleaned.push(' ');
                continue;
            }
            break;
        }
        if !in_tag && lower[i..].starts_with("<style") {
            if let Some(end) = lower[i..].find("</style>") {
                i += end + 8;
                cleaned.push(' ');
                continue;
            }
            break;
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
        match ch {
            '<' => {
                in_tag = true;
                cleaned.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => cleaned.push(ch),
            _ => {}
        }
    }
    let normalized = cleaned
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"");
    let compact: String = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        compact
    } else {
        let prefix: String = compact.chars().take(max_chars).collect();
        format!("{}…", prefix.trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_sorts_dashboard_list() {
        let raw = json!({
            "dir": "/var/lib/clarp/dashboards",
            "dashboards": [
                {"id": "z-board", "title": "Z Board", "kind": "html", "order": 20},
                {"id": "fleet-health", "title": "Fleet Health", "kind": "native", "order": 10, "refresh_interval_sec": 30, "has_command": true}
            ]
        });
        let list = parse_list(raw.as_object().unwrap());
        assert_eq!(list.dir, "/var/lib/clarp/dashboards");
        assert_eq!(list.dashboards.len(), 2);
        assert_eq!(list.dashboards[0].id, "fleet-health");
        assert_eq!(list.dashboards[0].kind, DashboardKind::Native);
        assert!(list.dashboards[0].has_command);
        assert_eq!(list.dashboards[1].id, "z-board");
        assert_eq!(list.dashboards[1].kind, DashboardKind::Html);
    }

    #[test]
    fn parses_full_native_dashboard_spec_all_blocks() {
        let raw = json!({
            "id": "fleet-health",
            "title": "Fleet Health",
            "subtitle": "Host vitals",
            "kind": "native",
            "has_command": true,
            "has_action_command": true,
            "spec": {
                "header": {"title": "Fleet Health", "subtitle": "Live", "badge": "Healthy", "badge_tone": "good"},
                "blocks": [
                    {"type": "pills", "items": [{"label": "Host OK", "tone": "good"}, {"label": "2 active", "tone": "accent"}]}
                ],
                "sections": [
                    {
                        "title": "Vitals",
                        "blocks": [
                            {"type": "metrics", "columns": 2, "items": [
                                {"label": "Load", "value": "0.42", "delta": "Normal", "tone": "good"},
                                {"label": "Memory", "value": "54%", "delta": "17/32 GB", "tone": "accent"}
                            ]},
                            {"type": "progress", "items": [
                                {"label": "Root Disk", "value": 61, "max": 100, "detail": "61% used", "tone": "warn"}
                            ]},
                            {"type": "chart", "title": "Requests", "items": [
                                {"label": "Mon", "value": 12, "tone": "accent"},
                                {"label": "Tue", "value": 24, "tone": "good"}
                            ]},
                            {"type": "list", "items": [
                                {"title": "Neon Fixer", "subtitle": "Working", "value": "12m", "badge": "Active", "tone": "good", "action": {"type": "open_chat", "session": "neon-fixer"}}
                            ]},
                            {"type": "table", "headers": ["Host", "State"], "rows": [["workstation-a", "live"], ["workstation-b", "live"]]},
                            {"type": "card", "title": "Notes", "body": "All checks nominal.", "tone": "info"},
                            {"type": "divider"},
                            {"type": "actions", "items": [
                                {"label": "Refresh", "style": "primary", "action": {"type": "refresh"}},
                                {"label": "Check", "style": "secondary", "action": {"type": "action", "id": "check", "payload": {"quick": "1"}}}
                            ]}
                        ]
                    }
                ]
            }
        });
        let detail = parse_detail(raw.as_object().unwrap()).expect("parses detail");
        assert_eq!(detail.summary.id, "fleet-health");
        let spec = detail.spec.expect("has native spec");
        assert_eq!(spec.header.as_ref().unwrap().badge, "Healthy");
        assert_eq!(spec.header.as_ref().unwrap().badge_tone, DashboardTone::Good);
        assert_eq!(spec.sections.len(), 2);
        assert_eq!(spec.sections[0].blocks.len(), 1);
        assert_eq!(spec.sections[1].blocks.len(), 8);
        match &spec.sections[1].blocks[1] {
            NativeDashboardBlock::Progress { items } => {
                assert!((items[0].ratio() - 0.61).abs() < 1e-6);
            }
            other => panic!("expected progress block, got {other:?}"),
        }
    }

    #[test]
    fn parses_html_dashboard_and_extracts_preview() {
        let raw = json!({
            "id": "focus-timer",
            "title": "Focus Timer",
            "kind": "html",
            "html": "<html><head><title>Focus</title><style>body{color:red}</style></head><body><h1>Deep Work</h1><p>25:00 ready</p><script>console.log('hi')</script></body></html>"
        });
        let detail = parse_detail(raw.as_object().unwrap()).expect("parses html detail");
        assert_eq!(detail.summary.kind, DashboardKind::Html);
        let preview = html_text_preview(detail.html.as_deref().unwrap(), 100);
        assert_eq!(preview, "Focus Deep Work 25:00 ready");
    }

    #[test]
    fn parses_action_result_fallbacks() {
        let res = parse_action_result(
            json!({"ok": true, "action": "check", "stdout": "All green", "refresh": true})
                .as_object()
                .unwrap(),
        );
        assert!(res.ok);
        assert_eq!(res.message, "All green");
        assert!(res.refresh);
    }
}
