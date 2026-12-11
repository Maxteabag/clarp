//! Organization shared agents, graduation/DLP turns, and shared artifacts callbacks.

use clarp_core::org_client::{self, OrgPublishArtifact, OrgTranscriptEntry, OrgTransferAgent};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    AppWindow, MessageBlock, OrgAgentTurnItem, OrgArtifactItem, OrgBridge, OrgSharedAgentItem,
    model_sync,
};

use super::{
    STATE, current_client, format_ts_ms, set_busy, set_error, set_status, short_hash, split_csv,
};

fn sync_agents_model(window: &AppWindow) {
    let (rows, selected) = STATE.with(|s| {
        let st = s.borrow();
        let sel = st
            .agents
            .iter()
            .find(|a| a.agent_id == st.selected_agent_id)
            .cloned();
        let rows: Vec<OrgSharedAgentItem> = st
            .agents
            .iter()
            .map(|a| OrgSharedAgentItem {
                agent_id: a.agent_id.clone().into(),
                name: a.name.clone().into(),
                group_slug: a.group_slug.clone().into(),
                mode: a.mode.clone().into(),
                summary: a.summary.clone().into(),
                skills_label: a.skills.join(", ").into(),
                redactions_count: a.redactions_count as i32,
                selected: a.agent_id == st.selected_agent_id,
            })
            .collect();
        (rows, sel)
    });
    let bridge = window.global::<OrgBridge>();
    model_sync::sync_model_rc(&bridge.get_shared_agents(), rows, |m| {
        bridge.set_shared_agents(m)
    });
    if let Some(ag) = selected {
        bridge.set_selected_agent_id(ag.agent_id.clone().into());
        bridge.set_selected_agent_name(ag.name.clone().into());
        bridge.set_selected_agent_summary(ag.summary.clone().into());
        bridge.set_selected_agent_meta(
            format!(
                "Group: {} · Mode: {} · Redactions: {}",
                ag.group_slug, ag.mode, ag.redactions_count
            )
            .into(),
        );
    } else {
        bridge.set_selected_agent_id(SharedString::new());
        bridge.set_selected_agent_name(SharedString::new());
        bridge.set_selected_agent_summary(SharedString::new());
        bridge.set_selected_agent_meta(SharedString::new());
    }
}

/// Keep an unsent draft with its recipient. A filter change can remove that
/// recipient altogether, in which case sending must follow the visible row.
fn select_agent(window: &AppWindow, next: String) {
    let bridge = window.global::<OrgBridge>();
    let draft = STATE.with(|s| {
        let mut state = s.borrow_mut();
        if state.selected_agent_id == next {
            return None;
        }
        let previous = std::mem::replace(&mut state.selected_agent_id, next.clone());
        let body = bridge.get_agent_turn_body();
        if !previous.is_empty() && !body.is_empty() {
            state.agent_drafts.insert(previous, body.to_string());
        }
        state.agent_turns.clear();
        Some(state.agent_drafts.remove(&next).unwrap_or_default())
    });
    if let Some(body) = draft {
        bridge.set_agent_turn_body(body.into());
        sync_agent_turns_model(window);
        set_busy(window, false);
    }
    sync_agents_model(window);
}

fn sync_agent_turns_model(window: &AppWindow) {
    let rows: Vec<OrgAgentTurnItem> = STATE.with(|s| {
        s.borrow()
            .agent_turns
            .iter()
            .map(|t| OrgAgentTurnItem {
                turn_id: t.turn_id.clone().into(),
                attributed_prompt: t.attributed_prompt.clone().into(),
                time_label: format_ts_ms(t.ts_ms).into(),
            })
            .collect()
    });
    let bridge = window.global::<OrgBridge>();
    model_sync::sync_model_rc(&bridge.get_agent_turns(), rows, |m| {
        bridge.set_agent_turns(m)
    });
}

fn sync_artifacts_model(window: &AppWindow) {
    let selected_id = STATE.with(|s| {
        s.borrow()
            .selected_artifact
            .as_ref()
            .map(|d| d.summary.artifact_id.clone())
            .unwrap_or_default()
    });
    let rows: Vec<OrgArtifactItem> = STATE.with(|s| {
        s.borrow()
            .artifacts
            .iter()
            .map(|a| OrgArtifactItem {
                artifact_id: a.artifact_id.clone().into(),
                title: a.title.clone().into(),
                summary: a.summary.clone().into(),
                scope: a.scope.clone().into(),
                content_type: a.content_type.clone().into(),
                sha_short: short_hash(&a.sha256).into(),
                selected: a.artifact_id == selected_id,
            })
            .collect()
    });
    let bridge = window.global::<OrgBridge>();
    model_sync::sync_model_rc(&bridge.get_artifacts(), rows, |m| bridge.set_artifacts(m));
}


pub(super) fn run_refresh_agents(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    let filter = window.global::<OrgBridge>().get_agents_group_filter().to_string();
    let request = STATE.with(|s| {
        let mut state = s.borrow_mut();
        state.agent_list_request = state.agent_list_request.wrapping_add(1);
        state.agent_list_request
    });
    set_busy(window, true);
    super::session::spawn(runtime, move |login| async move {
        let slug = filter.trim();
        let res = client.list_agents((!slug.is_empty()).then_some(slug)).await;
        login.deliver(move |window| {
            if STATE.with(|s| s.borrow().agent_list_request != request) {
                return;
            }
            match res {
                Ok(agents) => {
                    let selected = STATE.with(|s| {
                        let mut state = s.borrow_mut();
                        state.agents = agents;
                        state.agents.iter()
                            .find(|agent| agent.agent_id == state.selected_agent_id)
                            .or_else(|| state.agents.first())
                            .map(|agent| agent.agent_id.clone())
                            .unwrap_or_default()
                    });
                    select_agent(&window, selected);
                    set_busy(&window, false);
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

pub(super) fn run_refresh_artifacts(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    let bridge = window.global::<OrgBridge>();
    let q = bridge.get_artifacts_query().to_string();
    let group_scope = bridge.get_artifacts_group_scope().to_string();
    let scope = if !group_scope.trim().is_empty() {
        group_scope
    } else {
        bridge.get_artifacts_scope().to_string()
    };
    set_busy(window, true);
    super::session::spawn(runtime, move |login| async move {
        let res = client
            .list_artifacts(
                (!scope.trim().is_empty() && scope != "all").then_some(scope.trim()),
                (!q.trim().is_empty()).then_some(q.trim()),
            )
            .await;
        login.deliver(move |window| {
            match res {
                Ok(list) => {
                    STATE.with(|s| s.borrow_mut().artifacts = list);
                    sync_artifacts_model(&window);
                    set_busy(&window, false);
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}


pub(super) fn wire(bridge: &OrgBridge<'_>) {
    // ---- Shared Agents callbacks
    bridge.on_refresh_agents(|| {
        if let Some(window) = crate::window() {
            run_refresh_agents(&window);
        }
    });

    bridge.on_select_agent(|agent_id| {
        let Some(window) = crate::window() else { return };
        if STATE.with(|s| s.borrow().agents.iter().any(|a| a.agent_id == agent_id.as_str())) {
            select_agent(&window, agent_id.to_string());
        }
    });

    bridge.on_send_agent_turn(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let agent_id = STATE.with(|s| s.borrow().selected_agent_id.clone());
        let body = b.get_agent_turn_body().to_string();
        if agent_id.is_empty() || body.trim().is_empty() {
            return;
        }
        b.set_agent_turn_body(SharedString::new());
        set_busy(&window, true);
        super::session::spawn(runtime, move |login| async move {
            let res = client.send_agent_turn(&agent_id, &body).await;
            login.deliver(move |window| {
                if STATE.with(|s| s.borrow().selected_agent_id != agent_id) {
                    // The acknowledgement belongs to the original recipient.
                    if let Err(err) = res {
                        set_error(&window, err);
                    }
                    return;
                }
                match res {
                    Ok(turn) => {
                        STATE.with(|s| s.borrow_mut().agent_turns.push(turn));
                        sync_agent_turns_model(&window);
                        set_status(&window, "Attributed turn sent to shared agent.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_graduate_agent(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let name = b.get_grad_name().to_string();
        let group = b.get_grad_group().to_string();
        let mode = b.get_grad_mode().to_string();
        let summary = b.get_grad_summary().to_string();
        let skills = split_csv(&b.get_grad_skills());
        let transcript_raw = b.get_grad_transcript().to_string();
        if name.trim().is_empty() || group.trim().is_empty() {
            set_error(&window, "Enter shared agent name and target group slug.");
            return;
        }
        let transcript: Vec<OrgTranscriptEntry> = transcript_raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|line| {
                if let Some((role, rest)) = line.split_once(':')
                    && matches!(role.trim(), "user" | "assistant" | "system")
                {
                    OrgTranscriptEntry {
                        role: role.trim().to_owned(),
                        text: rest.trim().to_owned(),
                    }
                } else {
                    OrgTranscriptEntry {
                        role: "user".to_owned(),
                        text: line.to_owned(),
                    }
                }
            })
            .collect();
        let req = OrgTransferAgent {
            name,
            group_slug: group,
            mode,
            summary,
            skills,
            artifacts: Vec::new(),
            transcript,
        };
        set_busy(&window, true);
        super::session::spawn(runtime, move |login| async move {
            let res = client.transfer_agent(&req).await;
            login.deliver(move |window| {
                match res {
                    Ok(tr) => {
                        let report = org_client::format_dlp_redaction_summary(
                            tr.redactions_count,
                            &tr.redacted_fields,
                        );
                        let b = window.global::<OrgBridge>();
                        b.set_dlp_report(report.into());
                        b.set_grad_name(SharedString::new());
                        b.set_grad_summary(SharedString::new());
                        b.set_grad_transcript(SharedString::new());
                        set_status(
                            &window,
                            format!("Graduated shared agent {} ({}).", tr.name, tr.agent_id),
                        );
                        run_refresh_agents(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- Artifacts callbacks
    bridge.on_refresh_artifacts(|| {
        if let Some(window) = crate::window() {
            run_refresh_artifacts(&window);
        }
    });

    bridge.on_select_artifact(|id| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let art_id = id.to_string();
        let request = STATE.with(|s| {
            let mut state = s.borrow_mut();
            state.artifact_request = state.artifact_request.wrapping_add(1);
            state.artifact_request
        });
        set_busy(&window, true);
        super::session::spawn(runtime, move |login| async move {
            let res = client.get_artifact(&art_id).await;
            login.deliver(move |window| {
                if STATE.with(|s| s.borrow().artifact_request != request) {
                    return;
                }
                match res {
                    Ok(detail) => {
                        let b = window.global::<OrgBridge>();
                        b.set_selected_artifact_id(detail.summary.artifact_id.clone().into());
                        b.set_selected_artifact_title(detail.summary.title.clone().into());
                        b.set_selected_artifact_meta(
                            format!(
                                "Scope: {} · {} · SHA-256: {} · {}",
                                detail.summary.scope,
                                detail.summary.content_type,
                                short_hash(&detail.summary.sha256),
                                format_ts_ms(detail.summary.created_at)
                            )
                            .into(),
                        );
                        b.set_selected_artifact_content(detail.content.clone().into());
                        STATE.with(|s| s.borrow_mut().selected_artifact = Some(detail));
                        sync_artifacts_model(&window);
                        set_busy(&window, false);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_publish_artifact(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let req = OrgPublishArtifact {
            title: b.get_pub_art_title().to_string(),
            summary: b.get_pub_art_summary().to_string(),
            content_type: b.get_pub_art_type().to_string(),
            content: b.get_pub_art_content().to_string(),
            scope: b.get_pub_art_scope().to_string(),
            source_room_id: None,
            source_agent: None,
        };
        if req.title.trim().is_empty() || req.content.trim().is_empty() {
            set_error(&window, "Enter artifact title and content.");
            return;
        }
        set_busy(&window, true);
        super::session::spawn(runtime, move |login| async move {
            let res = client.publish_artifact(&req).await;
            login.deliver(move |window| {
                match res {
                    Ok(created) => {
                        let b = window.global::<OrgBridge>();
                        b.set_pub_art_title(SharedString::new());
                        b.set_pub_art_summary(SharedString::new());
                        b.set_pub_art_content(SharedString::new());
                        b.set_show_publish_artifact(false);
                        set_status(
                            &window,
                            format!("Published shared artifact {}.", created.artifact_id),
                        );
                        run_refresh_artifacts(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_open_artifact_in_panel(|| {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
            return;
        };
        let detail = STATE.with(|s| s.borrow().selected_artifact.clone());
        let Some(detail) = detail else { return };
        let is_html = detail
            .summary
            .content_type
            .to_ascii_lowercase()
            .contains("html");
        let blocks: Vec<MessageBlock> = clarp_engine::blocks::blocks(&detail.content)
            .iter()
            .map(|b| crate::view::message_block(b, false))
            .collect();
        if *app.overlay.borrow() != "report" {
            crate::commands::open_overlay(&app, &window, "report");
        }
        crate::artifact_panel::show_report(
            &app,
            &window,
            &detail.summary.artifact_id,
            &detail.summary.title,
            &detail.summary.summary,
            &detail.summary.scope,
            is_html,
            false,
            0,
            ModelRc::new(VecModel::from(blocks)),
            &detail.content,
        );
    });

}
