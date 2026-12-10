//! Pure headless presenter for the Intentions surface and detail drawer.

use chrono::{DateTime, Local, Utc};
use clarp_core::intentions::IntentionItem;

use crate::ports::{IntentionsDataPort, Presenter};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntentionRowVm {
    pub id: String,
    pub title: String,
    pub status: String,
    pub status_label: String,
    pub tone: String,
    pub owner_label: String,
    pub owner_session: String,
    pub checkpoint: String,
    pub evidence_count: i32,
    pub prompt_count: i32,
    pub progress: f32,
    pub progress_label: String,
    pub live_working: bool,
    pub updated_label: String,
    pub tracked: bool,
    pub linked_plan_id: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntentionPromptVm {
    pub text: String,
    pub session: String,
    pub time_label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntentionEvidenceVm {
    pub kind: String,
    pub label: String,
    pub target: String,
    pub clickable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntentionHistoryVm {
    pub status_label: String,
    pub tone: String,
    pub actor: String,
    pub note: String,
    pub time_label: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntentionDetailVm {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub status: String,
    pub status_label: String,
    pub tone: String,
    pub tracked: bool,
    pub owner_label: String,
    pub owner_session: String,
    pub live_state: String,
    pub workers: String,
    pub checkpoint: String,
    pub progress: f32,
    pub progress_label: String,
    pub updated_label: String,
    pub linked_plan_id: String,
    pub prompts: Vec<IntentionPromptVm>,
    pub evidence: Vec<IntentionEvidenceVm>,
    pub history: Vec<IntentionHistoryVm>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntentionsSurfaceVm {
    pub items: Vec<IntentionRowVm>,
    pub uncaptured: Vec<IntentionRowVm>,
    pub filter: String,
    pub query: String,
    pub count_active: i32,
    pub count_attention: i32,
    pub count_done: i32,
    pub count_all: i32,
    pub count_uncaptured: i32,
    pub loading: bool,
    pub mutating: bool,
    pub error: String,
    pub notice: String,
    pub evidence_gate_id: String,
    pub evidence_gate_message: String,
    pub selected: Option<IntentionDetailVm>,
}

/// Stateless presenter projecting [`IntentionsSurfaceVm`] from an [`IntentionsDataPort`].
#[derive(Debug, Default, Clone, Copy)]
pub struct IntentionsPresenter;

impl<'a, P: IntentionsDataPort + ?Sized> Presenter<(&'a P, DateTime<Utc>), IntentionsSurfaceVm>
    for IntentionsPresenter
{
    fn project(&self, (port, now): (&'a P, DateTime<Utc>)) -> IntentionsSurfaceVm {
        project_intentions_surface(port, now)
    }
}

pub fn format_relative_stamp(epoch_ms: i64, now: DateTime<Utc>) -> String {
    if epoch_ms <= 0 {
        return String::new();
    }
    let Some(utc) = DateTime::<Utc>::from_timestamp_millis(epoch_ms) else {
        return String::new();
    };
    let delta = now.signed_duration_since(utc);
    if delta.num_seconds() < 60 {
        return "just now".to_owned();
    }
    if delta.num_minutes() < 60 {
        return format!("{}m ago", delta.num_minutes());
    }
    if delta.num_hours() < 24 {
        return format!("{}h ago", delta.num_hours());
    }
    if delta.num_days() < 7 {
        return format!("{}d ago", delta.num_days());
    }
    utc.with_timezone(&Local).format("%b %d").to_string()
}

pub fn progress_parts(item: &IntentionItem) -> (f32, String) {
    let Some(p) = item.effective_progress() else {
        return (-1.0, String::new());
    };
    let pct = (p * 100.0).round() as i32;
    let label = if item.total_steps > 0 {
        format!("{}/{} · {pct}%", item.completed_steps, item.total_steps)
    } else {
        format!("{pct}%")
    };
    (p as f32, label)
}

pub fn owner_label_for(port: &(impl IntentionsDataPort + ?Sized), item: &IntentionItem) -> String {
    if !item.owner_name.is_empty() {
        return item.owner_name.clone();
    }
    if !item.owner_session.is_empty() {
        return port.chat_name(&item.owner_session);
    }
    "Unassigned".to_owned()
}

pub fn project_intention_row(
    port: &(impl IntentionsDataPort + ?Sized),
    item: &IntentionItem,
    selected_id: &str,
    now: DateTime<Utc>,
) -> IntentionRowVm {
    let (progress, progress_label) = progress_parts(item);
    IntentionRowVm {
        id: item.id.clone(),
        title: item.title.clone(),
        status: item.status.as_str().to_owned(),
        status_label: item.status.label().to_owned(),
        tone: item.status.tone().to_owned(),
        owner_label: owner_label_for(port, item),
        owner_session: item.owner_session.clone(),
        checkpoint: item.checkpoint.clone(),
        evidence_count: item.evidence.len() as i32,
        prompt_count: item.all_prompt_entries().len() as i32,
        progress,
        progress_label,
        live_working: item.is_live_working(),
        updated_label: format_relative_stamp(item.updated_at, now),
        tracked: item.is_tracked(),
        linked_plan_id: item.linked_plan_id.clone(),
        selected: item.id == selected_id,
    }
}

pub fn project_intentions_surface(
    port: &(impl IntentionsDataPort + ?Sized),
    now: DateTime<Utc>,
) -> IntentionsSurfaceVm {
    let selected_id = port.selected_intention_id();
    let items: Vec<IntentionRowVm> = port
        .filtered_intentions()
        .into_iter()
        .map(|item| project_intention_row(port, item, selected_id, now))
        .collect();
    let uncaptured: Vec<IntentionRowVm> = port
        .filtered_uncaptured_intentions()
        .into_iter()
        .map(|item| project_intention_row(port, item, selected_id, now))
        .collect();
    let summary = port.intentions_summary();
    let (evidence_gate_id, evidence_gate_message) = match port.intentions_evidence_gate() {
        Some((id, msg)) => (id.to_owned(), msg.to_owned()),
        None => (String::new(), String::new()),
    };
    let selected = port.selected_intention().map(|sel| {
        let (progress, progress_label) = progress_parts(sel);
        let workers = sel
            .worker_sessions
            .iter()
            .map(|w| port.chat_name(w))
            .collect::<Vec<_>>()
            .join(", ");
        let prompts = sel
            .all_prompt_entries()
            .into_iter()
            .map(|entry| IntentionPromptVm {
                text: entry.text,
                session: if entry.session.is_empty() {
                    String::new()
                } else {
                    port.chat_name(&entry.session)
                },
                time_label: format_relative_stamp(entry.timestamp_ms, now),
            })
            .collect();
        let evidence = sel
            .evidence
            .iter()
            .map(|ev| IntentionEvidenceVm {
                kind: ev.kind.clone(),
                label: ev.display_label().to_owned(),
                target: ev.target.clone(),
                clickable: ev.web_url().is_some(),
            })
            .collect();
        let history = sel
            .status_history
            .iter()
            .rev()
            .map(|h| IntentionHistoryVm {
                status_label: h.status.label().to_owned(),
                tone: h.status.tone().to_owned(),
                actor: h.actor.clone(),
                note: h.note.clone(),
                time_label: format_relative_stamp(h.at_ms, now),
            })
            .collect();
        IntentionDetailVm {
            id: sel.id.clone(),
            title: sel.title.clone(),
            summary: sel.summary.clone(),
            status: sel.status.as_str().to_owned(),
            status_label: sel.status.label().to_owned(),
            tone: sel.status.tone().to_owned(),
            tracked: sel.is_tracked(),
            owner_label: owner_label_for(port, sel),
            owner_session: sel.owner_session.clone(),
            live_state: if sel.is_live_working() {
                sel.live_state.replace('_', " ")
            } else {
                String::new()
            },
            workers,
            checkpoint: sel.checkpoint.clone(),
            progress,
            progress_label,
            updated_label: format_relative_stamp(sel.updated_at, now),
            linked_plan_id: sel.linked_plan_id.clone(),
            prompts,
            evidence,
            history,
        }
    });

    IntentionsSurfaceVm {
        items,
        uncaptured,
        filter: port.intentions_filter().id().to_owned(),
        query: port.intentions_query().to_owned(),
        count_active: summary.active_open_count() as i32,
        count_attention: summary.attention as i32,
        count_done: summary.finished_count() as i32,
        count_all: summary.total as i32,
        count_uncaptured: summary.uncaptured_count.max(port.uncaptured_count()) as i32,
        loading: port.intentions_loading(),
        mutating: port.intentions_mutating(),
        error: port.intentions_error().to_owned(),
        notice: port.intentions_notice().to_owned(),
        evidence_gate_id,
        evidence_gate_message,
        selected,
    }
}
