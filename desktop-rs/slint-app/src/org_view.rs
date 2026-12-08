//! Organization surface (`org.slint`): connects to self-hosted `pod-org-host`
//! covering Tier 1/2 Auth (Bootstrap, Invites, Device Code, Runners, OIDC/PKCE,
//! SCIM 2.0), Rooms with real-time event streaming & emergency Stop/Resume,
//! Shared Org Agents with server-side DLP scrubber reports, Shared Artifacts,
//! Groups & Signed Ed25519 Policy Bundles, MCP Registry & Approval Cards, and
//! Immutable Hash-Chained Audit Log verification.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use chrono::{Local, TimeZone};
use clarp_core::org_client::{
    self, OrgAgentTurnResult, OrgArtifactDetail, OrgArtifactSummary, OrgBundleFetch, OrgConfig,
    OrgCreateRoom, OrgGroupPolicyInput, OrgOidcConfig, OrgPolicyInput, OrgPolicyRule,
    OrgPublishArtifact, OrgRegisterMcpServer, OrgRoomMessage, OrgRoomStreamEvent, OrgRoomSummary,
    OrgSendRoomMessage, OrgSharedAgent, OrgSignedBundle, OrgTranscriptEntry, OrgTransferAgent,
    OrgUserProfile,
};
use clarp_net::org::{OrgHttpClient, OrgRoomStreamSignal};
use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tokio::task::JoinHandle;

use crate::{
    App, AppWindow, MessageBlock, OrgAgentTurnItem, OrgApprovalItem, OrgArtifactItem, OrgAuditRow,
    OrgBridge, OrgDirectoryUserItem, OrgMcpServerItem, OrgRoomItem, OrgRoomMessageItem,
    OrgScimUserItem, OrgSharedAgentItem, OrgSkillItem, model_sync,
};

#[derive(Default)]
struct OrgState {
    config: OrgConfig,
    rooms: Vec<OrgRoomSummary>,
    selected_room_id: String,
    room_messages: Vec<OrgRoomMessage>,
    room_stream: Option<JoinHandle<()>>,
    agents: Vec<OrgSharedAgent>,
    selected_agent_id: String,
    agent_turns: Vec<OrgAgentTurnResult>,
    artifacts: Vec<OrgArtifactSummary>,
    selected_artifact: Option<OrgArtifactDetail>,
    bundle_etag: Option<String>,
}

thread_local! {
    static STATE: RefCell<OrgState> = RefCell::new(OrgState::default());
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_role_map(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in raw.split(',') {
        if let Some((k, v)) = entry.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map
}

fn format_role_map(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn short_hash(hash: &str) -> String {
    if hash.len() <= 12 {
        hash.to_owned()
    } else {
        hash[..12].to_owned()
    }
}

fn format_ts_ms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => ts_ms.to_string(),
    }
}

fn set_busy(window: &AppWindow, busy: bool) {
    window.global::<OrgBridge>().set_busy(busy);
}

fn set_error(window: &AppWindow, msg: impl Into<String>) {
    let bridge = window.global::<OrgBridge>();
    bridge.set_busy(false);
    bridge.set_error_message(msg.into().into());
}

fn set_status(window: &AppWindow, msg: impl Into<String>) {
    let bridge = window.global::<OrgBridge>();
    bridge.set_busy(false);
    bridge.set_error_message(SharedString::new());
    bridge.set_status_message(msg.into().into());
}

fn stop_room_stream() {
    STATE.with(|s| {
        if let Some(handle) = s.borrow_mut().room_stream.take() {
            handle.abort();
        }
    });
    if let Some(window) = crate::window() {
        window.global::<OrgBridge>().set_room_stream_live(false);
    }
}

fn current_client(window: &AppWindow) -> Option<(tokio::runtime::Handle, OrgHttpClient, OrgConfig)> {
    let app = crate::app()?;
    let runtime = app.engine.borrow().runtime();
    let url_input = window.global::<OrgBridge>().get_server_url().to_string();
    let cfg = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let norm = org_client::normalize_org_base_url(&url_input);
        if !norm.is_empty() && st.config.base_url != norm {
            st.config.base_url = norm;
            st.config.save(app.engine.borrow_mut().settings_mut());
        }
        st.config.clone()
    });
    let client = OrgHttpClient::from_config(&cfg);
    Some((runtime, client, cfg))
}

fn sync_config_to_bridge(window: &AppWindow, cfg: &OrgConfig) {
    let bridge = window.global::<OrgBridge>();
    let base = cfg.effective_base_url();
    if bridge.get_server_url().as_str() != base.as_str() {
        bridge.set_server_url(base.into());
    }
    bridge.set_org_name(cfg.org_name.clone().into());
    bridge.set_org_id(cfg.org_id.clone().into());
    bridge.set_signed_in(cfg.has_session());
    bridge.set_user_id(cfg.user_id.clone().into());
    bridge.set_user_role(cfg.role.clone().into());
    bridge.set_device_id(cfg.device_id.clone().into());
    if !cfg.scim_token.is_empty() && bridge.get_scim_token().is_empty() {
        bridge.set_scim_token(cfg.scim_token.clone().into());
    }
}

fn apply_profile_to_bridge(window: &AppWindow, profile: &OrgUserProfile) {
    let bridge = window.global::<OrgBridge>();
    bridge.set_user_id(profile.id.clone().into());
    bridge.set_user_display_name(profile.display_name.clone().into());
    bridge.set_user_email(profile.email.clone().into());
    bridge.set_user_role(profile.role.clone().into());
    bridge.set_user_groups_label(profile.groups.join(", ").into());
    bridge.set_user_admin_groups_label(profile.admin_groups.join(", ").into());
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.config.user_id = profile.id.clone();
        st.config.role = profile.role.clone();
        if let Some(app) = crate::app() {
            st.config.save(app.engine.borrow_mut().settings_mut());
        }
    });
}

fn apply_bundle_to_bridge(window: &AppWindow, bundle: &OrgSignedBundle) {
    let bridge = window.global::<OrgBridge>();
    bridge.set_bundle_revision(bundle.revision.to_string().into());
    bridge.set_bundle_classification(bundle.effective_classification.clone().into());
    bridge.set_bundle_local_stt(
        if bundle.require_local_stt {
            "Local STT required"
        } else {
            "Local STT optional"
        }
        .into(),
    );
    bridge.set_bundle_signature(bundle.signature.clone().into());
    bridge.set_bundle_etag(bundle.etag.clone().unwrap_or_default().into());
    let summary = format!(
        "Org rules: {} · Group rules: {} · Denied tools: {} · Denied domains: {} · Skills: {} · MCP servers: {}",
        bundle.org_rules.len(),
        bundle.group_rules.len(),
        if bundle.denied_tools.is_empty() {
            "none".to_owned()
        } else {
            bundle.denied_tools.join(", ")
        },
        if bundle.denied_domains.is_empty() {
            "none".to_owned()
        } else {
            bundle.denied_domains.join(", ")
        },
        bundle.skills.len(),
        bundle.mcp_servers.len(),
    );
    bridge.set_bundle_summary(summary.into());
}

fn sync_rooms_model(window: &AppWindow) {
    let (items, selected) = STATE.with(|s| {
        let st = s.borrow();
        let sel = st
            .rooms
            .iter()
            .find(|r| r.room_id == st.selected_room_id)
            .cloned();
        let rows: Vec<OrgRoomItem> = st
            .rooms
            .iter()
            .map(|r| OrgRoomItem {
                room_id: r.room_id.clone().into(),
                name: r.name.clone().into(),
                kind: r.kind.clone().into(),
                group_slug: r.group_slug.clone().unwrap_or_default().into(),
                max_hops: r.max_hops as i32,
                stopped: r.stopped,
                selected: r.room_id == st.selected_room_id,
            })
            .collect();
        (rows, sel)
    });
    let bridge = window.global::<OrgBridge>();
    model_sync::sync_model_rc(&bridge.get_rooms(), items, |m| bridge.set_rooms(m));
    if let Some(room) = selected {
        bridge.set_selected_room_id(room.room_id.clone().into());
        bridge.set_selected_room_name(room.name.clone().into());
        let meta = format!(
            "ID: {} · {} · max hops {}",
            room.room_id,
            room.group_slug
                .as_deref()
                .map(|g| format!("group:{g}"))
                .unwrap_or_else(|| room.kind.clone()),
            room.max_hops
        );
        bridge.set_selected_room_meta(meta.into());
        bridge.set_selected_room_stopped(room.stopped);
    } else {
        bridge.set_selected_room_id(SharedString::new());
        bridge.set_selected_room_name(SharedString::new());
        bridge.set_selected_room_meta(SharedString::new());
        bridge.set_selected_room_stopped(false);
    }
}

fn sync_room_messages_model(window: &AppWindow) {
    let rows: Vec<OrgRoomMessageItem> = STATE.with(|s| {
        s.borrow()
            .room_messages
            .iter()
            .map(|m| OrgRoomMessageItem {
                id: m.id.clone().into(),
                seq: m.seq as i32,
                from_display_name: m.from_display_name.clone().into(),
                from_agent: m.from_agent.clone().unwrap_or_default().into(),
                trust_tier: m.trust_tier.clone().into(),
                body: m.body.clone().into(),
                hop_count: m.hop_count as i32,
                time_label: format_ts_ms(m.ts_ms).into(),
            })
            .collect()
    });
    let bridge = window.global::<OrgBridge>();
    model_sync::sync_model_rc(&bridge.get_room_messages(), rows, |m| {
        bridge.set_room_messages(m)
    });
}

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

// ---- Async actions

fn run_check_health(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    set_busy(window, true);
    let has_session = cfg.has_session();
    runtime.spawn(async move {
        let health_res = client.healthz().await;
        let me_res = if health_res.is_ok() && has_session {
            Some(client.me().await)
        } else {
            None
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match health_res {
                Ok(h) => {
                    let bridge = window.global::<OrgBridge>();
                    bridge.set_server_healthy(h.ok);
                    bridge.set_org_name(h.org_name.clone().into());
                    bridge.set_org_id(h.org_id.clone().into());
                    bridge.set_org_public_key(h.public_key.clone().into());
                    bridge.set_org_version(h.version.clone().into());
                    STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        st.config.org_name = h.org_name.clone();
                        st.config.org_id = h.org_id.clone();
                        if let Some(app) = crate::app() {
                            st.config.save(app.engine.borrow_mut().settings_mut());
                        }
                    });
                    match me_res {
                        Some(Ok(profile)) => {
                            apply_profile_to_bridge(&window, &profile);
                            set_status(&window, format!("Connected to {}", h.org_name));
                        }
                        Some(Err(err)) => {
                            set_error(&window, format!("Server reachable, session error: {err}"));
                        }
                        None => {
                            set_status(&window, format!("Server reachable: {}", h.org_name));
                        }
                    }
                }
                Err(err) => {
                    window.global::<OrgBridge>().set_server_healthy(false);
                    set_error(&window, err);
                }
            }
        });
    });
}

fn save_auth_session(window: &AppWindow, session: org_client::OrgAuthSession, notice: &str) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.config.access_token = session.access_token.clone();
        st.config.refresh_token = session.refresh_token.clone();
        st.config.device_id = session.device_id.clone();
        st.config.user_id = session.user.id.clone();
        st.config.role = session.user.role.clone();
        if let Some(app) = crate::app() {
            st.config.save(app.engine.borrow_mut().settings_mut());
        }
        sync_config_to_bridge(window, &st.config);
    });
    apply_profile_to_bridge(window, &session.user);
    set_status(window, notice);
    run_check_health(window);
}

fn run_refresh_rooms(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    set_busy(window, true);
    runtime.spawn(async move {
        let res = client.list_rooms().await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match res {
                Ok(rooms) => {
                    let auto_select = STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        st.rooms = rooms;
                        if st.selected_room_id.is_empty() {
                            st.rooms.first().map(|r| r.room_id.clone())
                        } else {
                            None
                        }
                    });
                    sync_rooms_model(&window);
                    set_busy(&window, false);
                    if let Some(first_id) = auto_select {
                        run_select_room(&window, first_id);
                    }
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

fn run_select_room(window: &AppWindow, room_id: String) {
    stop_room_stream();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.selected_room_id = room_id.clone();
        st.room_messages.clear();
    });
    sync_rooms_model(window);
    sync_room_messages_model(window);

    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() || room_id.is_empty() {
        return;
    }
    set_busy(window, true);
    let stream_rt = runtime.clone();
    let stream_client = client.clone();
    let rid_for_history = room_id.clone();
    runtime.spawn(async move {
        let hist = client.room_history(&rid_for_history, 0, 100).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            let still_selected = STATE.with(|s| s.borrow().selected_room_id == rid_for_history);
            if !still_selected {
                return;
            }
            match hist {
                Ok(msgs) => {
                    let last_seq = msgs.last().map_or(0, |m| m.seq);
                    STATE.with(|s| s.borrow_mut().room_messages = msgs);
                    sync_room_messages_model(&window);
                    set_busy(&window, false);

                    let rid_stream = rid_for_history.clone();
                    let handle = stream_client.spawn_room_events_stream(
                        &stream_rt,
                        rid_stream.clone(),
                        last_seq,
                        move |signal| {
                            let target_room = rid_stream.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                let Some(window) = crate::window() else { return };
                                if window.get_surface() != "organization" {
                                    stop_room_stream();
                                    return;
                                }
                                let active = STATE.with(|s| s.borrow().selected_room_id == target_room);
                                if !active {
                                    return;
                                }
                                match signal {
                                    OrgRoomStreamSignal::Connected(live) => {
                                        window.global::<OrgBridge>().set_room_stream_live(live);
                                    }
                                    OrgRoomStreamSignal::Event(OrgRoomStreamEvent::Message(msg)) => {
                                        let appended = STATE.with(|s| {
                                            let mut st = s.borrow_mut();
                                            if st.room_messages.iter().any(|m| m.seq == msg.seq) {
                                                false
                                            } else {
                                                st.room_messages.push(msg);
                                                true
                                            }
                                        });
                                        if appended {
                                            sync_room_messages_model(&window);
                                        }
                                    }
                                    OrgRoomStreamSignal::Event(OrgRoomStreamEvent::RoomStopped {
                                        room_id,
                                        ..
                                    }) => {
                                        STATE.with(|s| {
                                            let mut st = s.borrow_mut();
                                            for r in &mut st.rooms {
                                                if r.room_id == room_id {
                                                    r.stopped = true;
                                                }
                                            }
                                        });
                                        sync_rooms_model(&window);
                                        set_status(&window, "Room halted by emergency stop.");
                                    }
                                    OrgRoomStreamSignal::Error(err) => {
                                        window.global::<OrgBridge>().set_room_stream_live(false);
                                        set_error(&window, err);
                                    }
                                }
                            });
                        },
                    );
                    STATE.with(|s| s.borrow_mut().room_stream = Some(handle));
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

fn run_refresh_agents(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    let filter = window.global::<OrgBridge>().get_agents_group_filter().to_string();
    set_busy(window, true);
    runtime.spawn(async move {
        let slug = filter.trim();
        let res = client.list_agents((!slug.is_empty()).then_some(slug)).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match res {
                Ok(agents) => {
                    STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        st.agents = agents;
                        if st.selected_agent_id.is_empty()
                            && let Some(first) = st.agents.first()
                        {
                            st.selected_agent_id = first.agent_id.clone();
                        }
                    });
                    sync_agents_model(&window);
                    set_busy(&window, false);
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

fn run_refresh_artifacts(window: &AppWindow) {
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
    runtime.spawn(async move {
        let res = client
            .list_artifacts(
                (!scope.trim().is_empty() && scope != "all").then_some(scope.trim()),
                (!q.trim().is_empty()).then_some(q.trim()),
            )
            .await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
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

fn run_refresh_policies(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    set_busy(window, true);
    runtime.spawn(async move {
        let me_res = client.me().await;
        let users_res = client.list_users().await;
        let skills_res = client.list_skills().await;
        let bundle_res = client.get_bundle(None).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            let bridge = window.global::<OrgBridge>();
            match me_res {
                Ok(profile) => apply_profile_to_bridge(&window, &profile),
                Err(err) => {
                    set_error(&window, err);
                    return;
                }
            }
            if let Ok(users) = users_res {
                let rows: Vec<OrgDirectoryUserItem> = users
                    .into_iter()
                    .map(|u| OrgDirectoryUserItem {
                        id: u.id.into(),
                        display_name: u.display_name.into(),
                        email: u.email.into(),
                        role: u.role.into(),
                        active: u.active,
                    })
                    .collect();
                model_sync::sync_model_rc(&bridge.get_directory_users(), rows, |m| {
                    bridge.set_directory_users(m)
                });
            }
            if let Ok(skills) = skills_res {
                let rows: Vec<OrgSkillItem> = skills
                    .into_iter()
                    .map(|sk| OrgSkillItem {
                        name: sk.name.into(),
                        version: sk.version.into(),
                        scope: sk.scope.into(),
                        sha_short: short_hash(&sk.sha256).into(),
                    })
                    .collect();
                model_sync::sync_model_rc(&bridge.get_skills(), rows, |m| bridge.set_skills(m));
            }
            if let Ok(OrgBundleFetch::Updated(bundle)) = bundle_res {
                STATE.with(|s| s.borrow_mut().bundle_etag = bundle.etag.clone());
                apply_bundle_to_bridge(&window, &bundle);
            }
            set_busy(&window, false);
        });
    });
}

fn run_refresh_mcp(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    set_busy(window, true);
    runtime.spawn(async move {
        let servers_res = client.list_mcp_servers().await;
        let approvals_res = client.list_approvals().await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            let bridge = window.global::<OrgBridge>();
            match servers_res {
                Ok(servers) => {
                    let rows: Vec<OrgMcpServerItem> = servers
                        .into_iter()
                        .map(|s| {
                            let endpoint = s
                                .url
                                .or(s.command)
                                .unwrap_or_else(|| "configured".to_owned());
                            OrgMcpServerItem {
                                id: s.id.into(),
                                name: s.name.into(),
                                transport: s.transport.into(),
                                endpoint_label: endpoint.into(),
                                scope: s.scope.into(),
                                policy: s.policy.into(),
                                approval_tools: s.requires_approval_tools.join(", ").into(),
                            }
                        })
                        .collect();
                    model_sync::sync_model_rc(&bridge.get_mcp_servers(), rows, |m| {
                        bridge.set_mcp_servers(m)
                    });
                }
                Err(err) => {
                    set_error(&window, err);
                    return;
                }
            }
            if let Ok(approvals) = approvals_res {
                let rows: Vec<OrgApprovalItem> = approvals
                    .into_iter()
                    .map(|a| OrgApprovalItem {
                        approval_id: a.approval_id.into(),
                        server_id: a.server_id.into(),
                        tool_name: a.tool_name.into(),
                        arguments_json: a.arguments_json.into(),
                        requested_by: a.requested_by_user_id.into(),
                        status: a.status.into(),
                        created_label: format_ts_ms(a.created_at).into(),
                    })
                    .collect();
                model_sync::sync_model_rc(&bridge.get_approvals(), rows, |m| {
                    bridge.set_approvals(m)
                });
            }
            set_busy(&window, false);
        });
    });
}

fn run_refresh_audit(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    let limit = window
        .global::<OrgBridge>()
        .get_audit_limit()
        .trim()
        .parse::<i64>()
        .unwrap_or(100)
        .clamp(1, 1000);
    set_busy(window, true);
    runtime.spawn(async move {
        let res = client.list_audit(0, limit).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match res {
                Ok(entries) => {
                    let bridge = window.global::<OrgBridge>();
                    let rows: Vec<OrgAuditRow> = entries
                        .into_iter()
                        .rev()
                        .map(|e| OrgAuditRow {
                            seq: e.seq as i32,
                            time_label: format_ts_ms(e.ts_ms).into(),
                            member: if e.actor_user_id.is_empty() {
                                "system".into()
                            } else {
                                e.actor_user_id.into()
                            },
                            action: e.action.into(),
                            resource: e.resource.into(),
                            outcome: e.outcome.into(),
                            hash_short: short_hash(&e.entry_hash).into(),
                        })
                        .collect();
                    model_sync::sync_model_rc(&bridge.get_audit_rows(), rows, |m| {
                        bridge.set_audit_rows(m)
                    });
                    set_busy(&window, false);
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

/// Wires all `OrgBridge` callbacks once at startup.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<OrgBridge>();

    bridge.on_select_tab(|tab| {
        let Some(window) = crate::window() else { return };
        let tab_str = tab.to_string();
        if tab_str != "rooms" {
            stop_room_stream();
        }
        window.global::<OrgBridge>().set_active_tab(tab);
        let signed_in = STATE.with(|s| s.borrow().config.has_session());
        if !signed_in {
            return;
        }
        match tab_str.as_str() {
            "connect" => run_check_health(&window),
            "rooms" => run_refresh_rooms(&window),
            "agents" => run_refresh_agents(&window),
            "artifacts" => run_refresh_artifacts(&window),
            "policies" => run_refresh_policies(&window),
            "mcp" => run_refresh_mcp(&window),
            "audit" => run_refresh_audit(&window),
            _ => {}
        }
    });

    bridge.on_dismiss_banner(|| {
        if let Some(window) = crate::window() {
            let b = window.global::<OrgBridge>();
            b.set_error_message(SharedString::new());
            b.set_status_message(SharedString::new());
        }
    });

    bridge.on_check_health(|| {
        if let Some(window) = crate::window() {
            run_check_health(&window);
        }
    });

    bridge.on_refresh_token(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, cfg)) = current_client(&window) else {
            return;
        };
        if cfg.refresh_token.is_empty() {
            set_error(&window, "No refresh token stored.");
            return;
        }
        set_busy(&window, true);
        let rt = cfg.refresh_token.clone();
        runtime.spawn(async move {
            let res = client.refresh(&rt).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(rotated) => {
                        STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            st.config.access_token = rotated.access_token;
                            st.config.refresh_token = rotated.refresh_token;
                            if let Some(app) = crate::app() {
                                st.config.save(app.engine.borrow_mut().settings_mut());
                            }
                            sync_config_to_bridge(&window, &st.config);
                        });
                        set_status(&window, "Access and refresh tokens rotated.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_revoke_device(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, cfg)) = current_client(&window) else {
            return;
        };
        if cfg.device_id.is_empty() {
            set_error(&window, "No enrolled device ID found.");
            return;
        }
        set_busy(&window, true);
        let dev_id = cfg.device_id.clone();
        runtime.spawn(async move {
            let res = client.revoke_device(&dev_id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => {
                        stop_room_stream();
                        STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            if let Some(app) = crate::app() {
                                st.config.clear_auth(app.engine.borrow_mut().settings_mut());
                            }
                            sync_config_to_bridge(&window, &st.config);
                        });
                        set_status(&window, "Device revoked and local session cleared.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_sign_out(|| {
        let Some(window) = crate::window() else { return };
        stop_room_stream();
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            if let Some(app) = crate::app() {
                st.config.clear_auth(app.engine.borrow_mut().settings_mut());
            }
            st.rooms.clear();
            st.room_messages.clear();
            st.agents.clear();
            st.artifacts.clear();
            st.selected_artifact = None;
            st.bundle_etag = None;
            sync_config_to_bridge(&window, &st.config);
        });
        set_status(&window, "Signed out of organization.");
    });

    bridge.on_submit_bootstrap(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let token = b.get_bootstrap_token().to_string();
        let name = b.get_bootstrap_name().to_string();
        let email = b.get_bootstrap_email().to_string();
        let device = b.get_bootstrap_device().to_string();
        if token.trim().is_empty() || name.trim().is_empty() || email.trim().is_empty() {
            set_error(&window, "Enter bootstrap token, display name, and email.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let dev = if device.trim().is_empty() {
                "Pod Desktop"
            } else {
                device.trim()
            };
            let res = client.bootstrap(&token, &name, &email, dev, None).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(session) => {
                        window
                            .global::<OrgBridge>()
                            .set_bootstrap_token(SharedString::new());
                        save_auth_session(&window, session, "Organization owner bootstrapped.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_submit_join(|| {
        let Some(window) = crate::window() else { return };
        let b = window.global::<OrgBridge>();
        let raw_input = b.get_join_input().to_string();
        let device = b.get_join_device().to_string();
        let parsed = org_client::parse_org_join_link(&raw_input);
        if parsed.code.is_empty() {
            set_error(&window, "Paste an invite code or pod://org-join link.");
            return;
        }
        if let Some(url) = parsed.server_url {
            b.set_server_url(url.into());
        }
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let dev = if device.trim().is_empty() {
                "Pod Desktop"
            } else {
                device.trim()
            };
            let res = client.join_invite(&parsed.code, dev, None).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(session) => {
                        window
                            .global::<OrgBridge>()
                            .set_join_input(SharedString::new());
                        save_auth_session(&window, session, "Joined organization successfully.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_submit_device_approve(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let code = window.global::<OrgBridge>().get_device_user_code().to_string();
        if code.trim().is_empty() {
            set_error(&window, "Enter the XXXX-XXXX device code to approve.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.device_approve(&code).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(apr) => {
                        let b = window.global::<OrgBridge>();
                        b.set_device_user_code(SharedString::new());
                        b.set_device_flow_result(format!("Approved host: {}", apr.host_id).into());
                        set_status(&window, format!("Approved device for host {}", apr.host_id));
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_start_device_flow(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let host = window.global::<OrgBridge>().get_device_host_name().to_string();
        let name = if host.trim().is_empty() {
            "Personal Pod Host".to_owned()
        } else {
            host
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.device_start(&name, None, "personal").await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(started) => {
                        let b = window.global::<OrgBridge>();
                        b.set_device_user_code(started.user_code.clone().into());
                        b.set_device_flow_result(
                            format!(
                                "User code: {} · Expires in {}s",
                                started.user_code, started.expires_in
                            )
                            .into(),
                        );
                        set_status(
                            &window,
                            format!("Device code {} ready for approval.", started.user_code),
                        );
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_submit_create_invite(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let email = b.get_invite_email().to_string();
        let name = b.get_invite_name().to_string();
        let role = b.get_invite_role().to_string();
        let groups = split_csv(&b.get_invite_groups());
        let rooms = split_csv(&b.get_invite_rooms());
        if email.trim().is_empty() || name.trim().is_empty() {
            set_error(&window, "Enter invitee email and display name.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client
                .create_invite(&email, &name, &role, &groups, &rooms, 3600)
                .await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(inv) => {
                        let b = window.global::<OrgBridge>();
                        b.set_created_invite_code(inv.code.into());
                        b.set_created_invite_url(inv.join_url.into());
                        set_status(&window, "Invite created (valid for 1 hour).");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_submit_create_runner(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let name = b.get_runner_name().to_string();
        let groups = split_csv(&b.get_runner_groups());
        if name.trim().is_empty() {
            set_error(&window, "Enter a runner name.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.create_runner(&name, &groups).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(r) => {
                        window.global::<OrgBridge>().set_created_runner_info(
                            format!(
                                "Runner ID: {} · Enrollment token: {}",
                                r.runner_id, r.enrollment_token
                            )
                            .into(),
                        );
                        set_status(&window, "Runner enrollment token generated.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_load_oidc(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.get_oidc_config().await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(cfg) => {
                        let b = window.global::<OrgBridge>();
                        b.set_oidc_enabled(cfg.enabled);
                        b.set_oidc_issuer_url(cfg.issuer_url.into());
                        b.set_oidc_client_id(cfg.client_id.into());
                        b.set_oidc_jwks_uri(cfg.jwks_uri.into());
                        b.set_oidc_auth_endpoint(cfg.authorization_endpoint.into());
                        b.set_oidc_token_endpoint(cfg.token_endpoint.into());
                        b.set_oidc_group_claim(cfg.group_claim.into());
                        b.set_oidc_role_map(format_role_map(&cfg.group_role_map).into());
                        set_status(&window, "Loaded OIDC configuration.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_save_oidc(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let cfg = OrgOidcConfig {
            enabled: b.get_oidc_enabled(),
            issuer_url: b.get_oidc_issuer_url().to_string(),
            client_id: b.get_oidc_client_id().to_string(),
            client_secret: None,
            jwks_uri: b.get_oidc_jwks_uri().to_string(),
            authorization_endpoint: b.get_oidc_auth_endpoint().to_string(),
            token_endpoint: b.get_oidc_token_endpoint().to_string(),
            group_claim: b.get_oidc_group_claim().to_string(),
            group_role_map: parse_role_map(&b.get_oidc_role_map()),
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.set_oidc_config(&cfg).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => set_status(&window, "Saved OIDC/PKCE configuration."),
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_generate_scim_token(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.create_scim_token().await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(tok) => {
                        window
                            .global::<OrgBridge>()
                            .set_scim_token(tok.scim_token.clone().into());
                        STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            st.config.scim_token = tok.scim_token;
                            if let Some(app) = crate::app() {
                                st.config.save(app.engine.borrow_mut().settings_mut());
                            }
                        });
                        set_status(&window, "Generated new SCIM 2.0 bearer token.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_refresh_scim_users(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let scim_tok = window.global::<OrgBridge>().get_scim_token().to_string();
        if scim_tok.trim().is_empty() {
            set_error(&window, "Generate or paste a SCIM bearer token first.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.scim_list_users(&scim_tok).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(users) => {
                        let b = window.global::<OrgBridge>();
                        let rows: Vec<OrgScimUserItem> = users
                            .into_iter()
                            .map(|u| OrgScimUserItem {
                                id: u.id.into(),
                                display_name: u.display_name.into(),
                                email: u.email.into(),
                                active: u.active,
                            })
                            .collect();
                        model_sync::sync_model_rc(&b.get_scim_users(), rows, |m| {
                            b.set_scim_users(m)
                        });
                        set_busy(&window, false);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_create_scim_user(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let scim_tok = b.get_scim_token().to_string();
        let email = b.get_scim_new_email().to_string();
        let name = b.get_scim_new_name().to_string();
        let role = b.get_scim_new_role().to_string();
        if scim_tok.trim().is_empty() || email.trim().is_empty() {
            set_error(&window, "SCIM token and user email are required.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let disp = if name.trim().is_empty() {
                email.clone()
            } else {
                name
            };
            let res = client
                .scim_create_user(
                    &scim_tok,
                    &email,
                    &disp,
                    &email,
                    (!role.trim().is_empty()).then_some(role.trim()),
                )
                .await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(u) => {
                        let b = window.global::<OrgBridge>();
                        b.set_scim_new_email(SharedString::new());
                        b.set_scim_new_name(SharedString::new());
                        set_status(&window, format!("Provisioned SCIM user {}", u.display_name));
                        b.invoke_refresh_scim_users();
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_toggle_scim_user(|user_id, active| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let scim_tok = window.global::<OrgBridge>().get_scim_token().to_string();
        if scim_tok.trim().is_empty() {
            set_error(&window, "SCIM bearer token is required.");
            return;
        }
        set_busy(&window, true);
        let uid = user_id.to_string();
        runtime.spawn(async move {
            let res = client.scim_deactivate_user(&scim_tok, &uid, active).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(u) => {
                        let msg = if u.active {
                            format!("Reactivated {}", u.display_name)
                        } else {
                            format!(
                                "Deactivated {} and revoked all active tokens.",
                                u.display_name
                            )
                        };
                        set_status(&window, msg);
                        window.global::<OrgBridge>().invoke_refresh_scim_users();
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- Rooms callbacks
    bridge.on_refresh_rooms(|| {
        if let Some(window) = crate::window() {
            run_refresh_rooms(&window);
        }
    });

    bridge.on_select_room(|room_id| {
        if let Some(window) = crate::window() {
            run_select_room(&window, room_id.to_string());
        }
    });

    bridge.on_create_room(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let name = b.get_new_room_name().to_string();
        let kind = b.get_new_room_kind().to_string();
        let group = b.get_new_room_group().to_string();
        let max_hops = b.get_new_room_max_hops().trim().parse::<i64>().unwrap_or(2);
        if name.trim().is_empty() {
            set_error(&window, "Enter a room name.");
            return;
        }
        let req = OrgCreateRoom {
            name,
            kind,
            group_slug: (!group.trim().is_empty()).then(|| group.trim().to_owned()),
            member_user_ids: Vec::new(),
            guest_user_ids: Vec::new(),
            max_hops,
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.create_room(&req).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(room) => {
                        let room_id = room.room_id.clone();
                        window
                            .global::<OrgBridge>()
                            .set_new_room_name(SharedString::new());
                        STATE.with(|s| s.borrow_mut().rooms.push(room));
                        sync_rooms_model(&window);
                        set_status(&window, "Room created.");
                        run_select_room(&window, room_id);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_send_room_message(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let room_id = STATE.with(|s| s.borrow().selected_room_id.clone());
        let body = b.get_room_composer_text().to_string();
        let agent = b.get_room_composer_agent().to_string();
        if room_id.is_empty() || body.trim().is_empty() {
            return;
        }
        let mentions: Vec<String> = body
            .split_whitespace()
            .filter(|w| w.starts_with('@') && w.len() > 1)
            .map(str::to_owned)
            .collect();
        let msg = OrgSendRoomMessage {
            body,
            from_agent: (!agent.trim().is_empty()).then(|| agent.trim().to_owned()),
            mentions,
            reply_to: None,
            hop_count: 0,
            artifacts: Vec::new(),
        };
        b.set_room_composer_text(SharedString::new());
        runtime.spawn(async move {
            let res = client.send_room_message(&room_id, &msg).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(sent) => {
                        let appended = STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            if st.selected_room_id == sent.room_id
                                && !st.room_messages.iter().any(|m| m.seq == sent.seq)
                            {
                                st.room_messages.push(sent);
                                true
                            } else {
                                false
                            }
                        });
                        if appended {
                            sync_room_messages_model(&window);
                        }
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_toggle_room_stopped(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let (room_id, stopped) = STATE.with(|s| {
            let st = s.borrow();
            let stopped = st
                .rooms
                .iter()
                .find(|r| r.room_id == st.selected_room_id)
                .is_some_and(|r| r.stopped);
            (st.selected_room_id.clone(), stopped)
        });
        if room_id.is_empty() {
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = if stopped {
                client.resume_room(&room_id).await
            } else {
                client.stop_room(&room_id).await
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => {
                        let next_stopped = !stopped;
                        STATE.with(|s| {
                            for r in &mut s.borrow_mut().rooms {
                                if r.room_id == room_id {
                                    r.stopped = next_stopped;
                                }
                            }
                        });
                        sync_rooms_model(&window);
                        set_status(
                            &window,
                            if next_stopped {
                                "Room halted (emergency stop active)."
                            } else {
                                "Room resumed; posting re-enabled."
                            },
                        );
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_load_peer_card(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.peer_card("self").await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(card) => {
                        let summary = format!(
                            "Peer Card ({}) · Protocol v{} · Capabilities: {} · Key: {}",
                            card.org_name,
                            card.protocol_version,
                            card.capabilities.join(", "),
                            short_hash(&card.public_key)
                        );
                        window
                            .global::<OrgBridge>()
                            .set_peer_card_summary(summary.into());
                        set_busy(&window, false);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- Shared Agents callbacks
    bridge.on_refresh_agents(|| {
        if let Some(window) = crate::window() {
            run_refresh_agents(&window);
        }
    });

    bridge.on_select_agent(|agent_id| {
        let Some(window) = crate::window() else { return };
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.selected_agent_id = agent_id.to_string();
            st.agent_turns.clear();
        });
        sync_agents_model(&window);
        sync_agent_turns_model(&window);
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
        runtime.spawn(async move {
            let res = client.send_agent_turn(&agent_id, &body).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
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
        runtime.spawn(async move {
            let res = client.transfer_agent(&req).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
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
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.get_artifact(&art_id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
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
        runtime.spawn(async move {
            let res = client.publish_artifact(&req).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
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

    // ---- Policies, Groups & Skills callbacks
    bridge.on_refresh_policies(|| {
        if let Some(window) = crate::window() {
            run_refresh_policies(&window);
        }
    });

    bridge.on_create_group(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let slug = b.get_new_group_slug().to_string();
        let name = b.get_new_group_name().to_string();
        let classification = b.get_new_group_classification().to_string();
        if slug.trim().is_empty() || name.trim().is_empty() {
            set_error(&window, "Enter both group slug and group name.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.create_group(&slug, &name, &classification).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(g) => {
                        let b = window.global::<OrgBridge>();
                        b.set_new_group_slug(SharedString::new());
                        b.set_new_group_name(SharedString::new());
                        set_status(
                            &window,
                            format!("Created group {} ({}).", g.name, g.data_classification),
                        );
                        run_refresh_policies(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_add_group_member(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let slug = b.get_member_group_slug().to_string();
        let user_id = b.get_member_user_id().to_string();
        let is_admin = b.get_member_is_admin();
        if slug.trim().is_empty() || user_id.trim().is_empty() {
            set_error(&window, "Enter group slug and User ID.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.add_group_member(&slug, &user_id, is_admin).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => {
                        set_status(&window, format!("Added member to group {slug}."));
                        run_refresh_policies(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_save_policy(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let target = b.get_policy_target().to_string();
        let group_slug = b.get_policy_group_slug().to_string();
        let classification = b.get_policy_classification().to_string();
        let local_stt = b.get_policy_require_local_stt();
        let denied_tools = split_csv(&b.get_policy_denied_tools());
        let denied_domains = split_csv(&b.get_policy_denied_domains());
        let rule_id = b.get_policy_rule_id().to_string();
        let rule_text = b.get_policy_rule_text().to_string();
        let enforcement = b.get_policy_rule_enforcement().to_string();
        let mut rules = Vec::new();
        if !rule_id.trim().is_empty() && !rule_text.trim().is_empty() {
            rules.push(OrgPolicyRule {
                id: rule_id.trim().to_owned(),
                text: rule_text.trim().to_owned(),
                enforcement: enforcement.trim().to_owned(),
                group_slug: None,
            });
        }
        if target == "group" && group_slug.trim().is_empty() {
            set_error(&window, "Enter target group slug for group policy.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = if target == "group" {
                let input = OrgGroupPolicyInput {
                    rules,
                    skills: Vec::new(),
                    denied_tools,
                    denied_domains,
                    data_classification: Some(classification),
                    require_local_stt: Some(local_stt),
                };
                client.set_group_policy(&group_slug, &input).await
            } else {
                let input = OrgPolicyInput {
                    rules,
                    denied_tools,
                    denied_domains,
                    data_classification: classification,
                    require_local_stt: local_stt,
                };
                client.set_org_policy(&input).await
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(rev) => {
                        set_status(&window, format!("Policy saved (revision {rev})."));
                        run_refresh_policies(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_publish_skill(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let name = b.get_skill_name().to_string();
        let version = b.get_skill_version().to_string();
        let scope = b.get_skill_scope().to_string();
        let content = b.get_skill_content().to_string();
        if name.trim().is_empty() || version.trim().is_empty() || content.trim().is_empty() {
            set_error(&window, "Enter skill name, version, and content.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.publish_skill(&name, &version, &scope, &content).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(sk) => {
                        let b = window.global::<OrgBridge>();
                        b.set_skill_name(SharedString::new());
                        b.set_skill_content(SharedString::new());
                        set_status(
                            &window,
                            format!("Published verified skill {}@{} (sha {}).", sk.name, sk.version, short_hash(&sk.sha256)),
                        );
                        run_refresh_policies(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_fetch_bundle(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let etag = STATE.with(|s| s.borrow().bundle_etag.clone());
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.get_bundle(etag.as_deref()).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(OrgBundleFetch::NotModified { .. }) => {
                        set_status(&window, "Signed policy bundle is up to date (unchanged).");
                    }
                    Ok(OrgBundleFetch::Updated(bundle)) => {
                        STATE.with(|s| s.borrow_mut().bundle_etag = bundle.etag.clone());
                        apply_bundle_to_bridge(&window, &bundle);
                        set_status(
                            &window,
                            format!("Fetched signed policy bundle revision {}.", bundle.revision),
                        );
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- MCP & Approvals callbacks
    bridge.on_refresh_mcp(|| {
        if let Some(window) = crate::window() {
            run_refresh_mcp(&window);
        }
    });

    bridge.on_register_mcp_server(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let id = b.get_mcp_id().to_string();
        let name = b.get_mcp_name().to_string();
        if id.trim().is_empty() || name.trim().is_empty() {
            set_error(&window, "Enter MCP server ID and display name.");
            return;
        }
        let mut upstream_headers = BTreeMap::new();
        let auth_hdr = b.get_mcp_auth_header().to_string();
        if !auth_hdr.trim().is_empty() {
            upstream_headers.insert("Authorization".to_owned(), auth_hdr.trim().to_owned());
        }
        let req = OrgRegisterMcpServer {
            id,
            name,
            transport: b.get_mcp_transport().to_string(),
            url: {
                let u = b.get_mcp_url().to_string();
                (!u.trim().is_empty()).then_some(u)
            },
            command: {
                let c = b.get_mcp_command().to_string();
                (!c.trim().is_empty()).then_some(c)
            },
            args: Vec::new(),
            scope: b.get_mcp_scope().to_string(),
            policy: b.get_mcp_policy().to_string(),
            requires_approval_tools: split_csv(&b.get_mcp_approval_tools()),
            upstream_headers,
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.register_mcp_server(&req).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(srv) => {
                        let b = window.global::<OrgBridge>();
                        b.set_mcp_id(SharedString::new());
                        b.set_mcp_name(SharedString::new());
                        b.set_mcp_auth_header(SharedString::new());
                        set_status(&window, format!("Registered MCP server {}.", srv.name));
                        run_refresh_mcp(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_test_mcp_gateway(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let server_id = b.get_mcp_test_server_id().to_string();
        let tool = b.get_mcp_test_tool_name().to_string();
        if server_id.trim().is_empty() {
            set_error(&window, "Enter a registered MCP Server ID.");
            return;
        }
        let (method, params): (&'static str, Value) = if tool.trim().is_empty() {
            ("tools/list", json!({}))
        } else {
            ("tools/call", json!({ "name": tool.trim(), "arguments": {} }))
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.call_mcp_gateway(&server_id, method, params, None).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(val) => {
                        let pretty = serde_json::to_string_pretty(&val).unwrap_or_default();
                        window
                            .global::<OrgBridge>()
                            .set_mcp_test_result(pretty.into());
                        set_status(&window, "MCP gateway call completed.");
                        run_refresh_mcp(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_resolve_approval(|approval_id, approved| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let note = window.global::<OrgBridge>().get_approval_note().to_string();
        let apr_id = approval_id.to_string();
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client
                .resolve_approval(
                    &apr_id,
                    approved,
                    (!note.trim().is_empty()).then_some(note.trim()),
                )
                .await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(card) => {
                        set_status(
                            &window,
                            format!("Approval {} marked {}.", card.approval_id, card.status),
                        );
                        run_refresh_mcp(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- Audit Log callbacks
    bridge.on_refresh_audit(|| {
        if let Some(window) = crate::window() {
            run_refresh_audit(&window);
        }
    });

    bridge.on_verify_audit_chain(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.verify_audit().await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(v) => {
                        let b = window.global::<OrgBridge>();
                        b.set_audit_verify_ok(v.ok);
                        let label = if v.ok {
                            format!("Chain valid · {} records checked", v.checked)
                        } else {
                            format!("Chain mismatch · {} records checked", v.checked)
                        };
                        b.set_audit_verify_status(label.clone().into());
                        if v.ok {
                            set_status(&window, label);
                        } else {
                            set_error(&window, label);
                        }
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });
}

/// Stops background room streaming when leaving the Organization surface.
pub fn clear_if_hidden(window: &AppWindow) {
    if window.get_surface() == "organization" {
        return;
    }
    stop_room_stream();
}

/// Refreshes whichever Organization sub-tab is currently visible (`F5`).
pub fn refresh_active(window: &AppWindow) {
    if window.get_surface() != "organization" {
        return;
    }
    match window.global::<OrgBridge>().get_active_tab().as_str() {
        "rooms" => run_refresh_rooms(window),
        "agents" => run_refresh_agents(window),
        "artifacts" => run_refresh_artifacts(window),
        "policies" => run_refresh_policies(window),
        "mcp" => run_refresh_mcp(window),
        "audit" => run_refresh_audit(window),
        _ => run_check_health(window),
    }
}

/// Opens the Organization surface, loading persisted `OrgConfig` from Settings.
pub fn open(app: &Rc<App>, window: &AppWindow) {
    window.set_surface("organization".into());
    crate::updates_view::clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::intentions_view::clear_if_hidden(window);
    crate::dashboards_view::clear_if_hidden(window);

    let cfg = {
        let engine = app.engine.borrow();
        OrgConfig::load(engine.settings())
    };
    STATE.with(|s| {
        s.borrow_mut().config = cfg.clone();
    });
    sync_config_to_bridge(window, &cfg);
    if !cfg.base_url.trim().is_empty() {
        run_check_health(window);
    }
    crate::motion::sync(app, window);
    window.invoke_focus_organization();
}
