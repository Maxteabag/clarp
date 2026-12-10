//! Pure headless presenter for Native Dashboards block projection and formatting.

use clarp_core::dashboards::{NativeDashboardAction, NativeDashboardBlock, NativeDashboardSpec};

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
