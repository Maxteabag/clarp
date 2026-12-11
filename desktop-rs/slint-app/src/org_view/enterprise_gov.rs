//! Enterprise Governance Console callbacks for `OrgGovBridge`:
//! - Org & Group Skills CRUD (`GET/POST/PUT/DELETE /v1/skills`)
//! - Org & Group MCP Servers CRUD (`GET/POST/PUT/DELETE /v1/mcp/servers`)
//! - Org & Group Model Routing (`GET/PUT /v1/routing/org`, `/v1/groups/{slug}/routing`)
//! - Managed Hosts Admin Registry (`GET/POST/DELETE /v1/managed-hosts`)

use std::collections::BTreeMap;

use clarp_core::host_mode::RoutingProfile;
use clarp_core::org_client::{
    OrgCreateManagedHost, OrgRegisterMcpServer, OrgRoutingPolicy, OrgUpsertSkill,
};
use clarp_presenter::org_governance as gov_presenter;
use slint::{ComponentHandle, SharedString};

use crate::{
    AppWindow, OrgApprovalItem, OrgBridge, OrgGovBridge, OrgGovMcpItem, OrgGovSkillItem,
    OrgManagedHostItem, OrgRoutingProfileItem, model_sync,
};

use super::{STATE, current_client, set_busy, set_error, set_status, split_csv};

pub(super) fn sync_governance_roles(window: &AppWindow, role: &str, admin_groups: &[String]) {
    let gov = window.global::<OrgGovBridge>();
    gov.set_is_org_admin(gov_presenter::is_org_admin(role));
    gov.set_is_governance_admin(gov_presenter::is_governance_admin(role, admin_groups));
}

fn active_scope_filter(filter: &str, group_input: &str) -> String {
    if filter == "group" {
        let slug = group_input.trim();
        if slug.is_empty() {
            "group".to_owned()
        } else {
            format!("group:{slug}")
        }
    } else {
        filter.to_owned()
    }
}

pub(super) fn sync_skills_model(window: &AppWindow) {
    let gov = window.global::<OrgGovBridge>();
    let filter = active_scope_filter(&gov.get_skills_scope_filter(), &gov.get_skills_group_filter());
    let query = gov.get_skills_search().to_string();
    let rows: Vec<OrgGovSkillItem> = STATE.with(|s| {
        gov_presenter::project_governance_skills(&s.borrow().gov_skills, &filter, &query)
            .into_iter()
            .map(|sk| OrgGovSkillItem {
                id: sk.id.into(),
                name: sk.name.into(),
                description: sk.description.into(),
                version: sk.version.into(),
                scope: sk.scope.into(),
                scope_tone: sk.scope_tone.into(),
                policy: sk.policy.into(),
                locked: sk.locked,
                enabled: sk.enabled,
                content: sk.content.into(),
                sha_short: sk.sha_short.into(),
            })
            .collect()
    });
    model_sync::sync_model_rc(&gov.get_gov_skills(), rows, |m| gov.set_gov_skills(m));
}

pub(super) fn sync_mcp_model(window: &AppWindow) {
    let gov = window.global::<OrgGovBridge>();
    let filter = active_scope_filter(&gov.get_mcp_scope_filter(), &gov.get_mcp_group_filter());
    let query = gov.get_mcp_search().to_string();
    let rows: Vec<OrgGovMcpItem> = STATE.with(|s| {
        gov_presenter::project_governance_mcp_servers(&s.borrow().gov_mcp_servers, &filter, &query)
            .into_iter()
            .map(|srv| OrgGovMcpItem {
                id: srv.id.into(),
                name: srv.name.into(),
                description: srv.description.into(),
                transport: srv.transport.into(),
                url: srv.url.into(),
                command: srv.command.into(),
                endpoint_label: srv.endpoint_label.into(),
                scope: srv.scope.into(),
                scope_tone: srv.scope_tone.into(),
                policy: srv.policy.into(),
                locked: srv.locked,
                enabled: srv.enabled,
                auth_mode: srv.auth_mode.into(),
                allowed_tools: srv.allowed_tools.into(),
                approval_tools: srv.approval_tools.into(),
            })
            .collect()
    });
    model_sync::sync_model_rc(&gov.get_gov_mcp_servers(), rows, |m| {
        gov.set_gov_mcp_servers(m)
    });
}

fn sync_routing_profiles_model(window: &AppWindow) {
    let gov = window.global::<OrgGovBridge>();
    let rows: Vec<OrgRoutingProfileItem> = STATE.with(|s| {
        gov_presenter::project_routing_profiles(&s.borrow().routing_profiles)
            .into_iter()
            .map(|p| OrgRoutingProfileItem {
                id: p.id.into(),
                label: p.label.into(),
                description: p.description.into(),
                upstream_model: p.upstream_model.into(),
                is_default: p.is_default,
                local_only: p.local_only,
            })
            .collect()
    });
    model_sync::sync_model_rc(&gov.get_routing_profiles(), rows, |m| {
        gov.set_routing_profiles(m)
    });
}

// ---- Async refreshes

pub(super) fn run_refresh_gov_skills(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else { return };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview tab first.");
        return;
    }
    set_busy(window, true);
    runtime.spawn(async move {
        let res = client.list_skills_scoped(None).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match res {
                Ok(skills) => {
                    STATE.with(|s| s.borrow_mut().gov_skills = skills);
                    sync_skills_model(&window);
                    set_busy(&window, false);
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

pub(super) fn run_refresh_gov_mcp(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else { return };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview tab first.");
        return;
    }
    set_busy(window, true);
    runtime.spawn(async move {
        let servers_res = client.list_mcp_servers_scoped(None).await;
        let approvals_res = client.list_approvals().await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match servers_res {
                Ok(servers) => {
                    STATE.with(|s| s.borrow_mut().gov_mcp_servers = servers);
                    sync_mcp_model(&window);
                }
                Err(err) => {
                    set_error(&window, err);
                    return;
                }
            }
            if let Ok(approvals) = approvals_res {
                let bridge = window.global::<OrgBridge>();
                let rows: Vec<OrgApprovalItem> = clarp_presenter::org::project_approvals(approvals)
                    .into_iter()
                    .map(|a| OrgApprovalItem {
                        approval_id: a.approval_id.into(),
                        server_id: a.server_id.into(),
                        tool_name: a.tool_name.into(),
                        arguments_json: a.arguments_json.into(),
                        requested_by: a.requested_by.into(),
                        status: a.status.into(),
                        created_label: a.created_label.into(),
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

pub(super) fn run_load_routing(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else { return };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview tab first.");
        return;
    }
    let gov = window.global::<OrgGovBridge>();
    let scope = gov.get_routing_scope().to_string();
    let group_slug = gov.get_routing_group_slug().to_string();
    if scope == "group" && group_slug.trim().is_empty() {
        set_error(window, "Enter a group slug to load group routing.");
        return;
    }
    set_busy(window, true);
    runtime.spawn(async move {
        let res = if scope == "group" {
            client.get_group_routing(&group_slug).await
        } else {
            client.get_org_routing().await
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match res {
                Ok(policy) => {
                    let gov = window.global::<OrgGovBridge>();
                    gov.set_routing_managed_mode(policy.managed_mode);
                    gov.set_routing_gateway_url(policy.gateway_url.into());
                    gov.set_routing_allow_raw_models(policy.allow_raw_models);
                    gov.set_routing_dlp_fallback(
                        policy.dlp_fallback_profile.unwrap_or_default().into(),
                    );
                    let profiles = if policy.profiles.is_empty() {
                        gov_presenter::default_routing_profiles()
                    } else {
                        policy.profiles
                    };
                    STATE.with(|s| s.borrow_mut().routing_profiles = profiles);
                    sync_routing_profiles_model(&window);
                    set_busy(&window, false);
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

pub(super) fn run_refresh_managed_hosts(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else { return };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview tab first.");
        return;
    }
    set_busy(window, true);
    runtime.spawn(async move {
        let res = client.list_managed_hosts().await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            match res {
                Ok(hosts) => {
                    let gov = window.global::<OrgGovBridge>();
                    let rows: Vec<OrgManagedHostItem> = gov_presenter::project_managed_hosts(&hosts)
                        .into_iter()
                        .map(|h| OrgManagedHostItem {
                            id: h.id.into(),
                            host_name: h.host_name.into(),
                            host_url: h.host_url.into(),
                            target_label: h.target_label.into(),
                            host_mode: h.host_mode.into(),
                            updated_label: h.updated_label.into(),
                        })
                        .collect();
                    model_sync::sync_model_rc(&gov.get_managed_hosts(), rows, |m| {
                        gov.set_managed_hosts(m)
                    });
                    set_busy(&window, false);
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

// ---- Callback wiring

pub(super) fn wire(gov: &OrgGovBridge<'_>) {
    // ---- Skills Governance
    gov.on_refresh_gov_skills(|| {
        if let Some(w) = crate::window() {
            run_refresh_gov_skills(&w);
        }
    });
    gov.on_filter_gov_skills(|| {
        if let Some(w) = crate::window() {
            sync_skills_model(&w);
        }
    });
    gov.on_edit_gov_skill(|id| {
        let Some(window) = crate::window() else { return };
        let target = id.to_string();
        let found = STATE.with(|s| {
            s.borrow()
                .gov_skills
                .iter()
                .find(|sk| sk.id == target || sk.name == target)
                .cloned()
        });
        if let Some(sk) = found {
            let g = window.global::<OrgGovBridge>();
            g.set_skill_edit_id(if sk.id.is_empty() { sk.name.clone() } else { sk.id }.into());
            g.set_skill_name(sk.name.into());
            g.set_skill_description(sk.description.into());
            g.set_skill_version(sk.version.into());
            g.set_skill_scope(sk.scope.into());
            g.set_skill_policy(sk.policy.into());
            g.set_skill_enabled(sk.enabled);
            g.set_skill_content(sk.content.into());
        }
    });
    gov.on_clear_skill_form(|| {
        if let Some(window) = crate::window() {
            let g = window.global::<OrgGovBridge>();
            g.set_skill_edit_id(SharedString::new());
            g.set_skill_name(SharedString::new());
            g.set_skill_description(SharedString::new());
            g.set_skill_version("1.0.0".into());
            g.set_skill_scope("org".into());
            g.set_skill_policy("approved".into());
            g.set_skill_enabled(true);
            g.set_skill_content(SharedString::new());
        }
    });
    gov.on_save_gov_skill(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else { return };
        let g = window.global::<OrgGovBridge>();
        let edit_id = g.get_skill_edit_id().to_string();
        let req = OrgUpsertSkill {
            id: (!edit_id.trim().is_empty()).then_some(edit_id),
            name: g.get_skill_name().to_string(),
            description: g.get_skill_description().to_string(),
            version: g.get_skill_version().to_string(),
            scope: g.get_skill_scope().to_string(),
            policy: g.get_skill_policy().to_string(),
            enabled: g.get_skill_enabled(),
            content: g.get_skill_content().to_string(),
        };
        if req.name.trim().is_empty() || req.version.trim().is_empty() || req.content.trim().is_empty() {
            set_error(&window, "Enter skill name, version, and markdown content.");
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.upsert_skill(&req).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(sk) => {
                        window.global::<OrgGovBridge>().invoke_clear_skill_form();
                        set_status(&window, format!("Saved skill {} v{} ({}).", sk.name, sk.version, sk.scope));
                        run_refresh_gov_skills(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });
    gov.on_delete_gov_skill(|id| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else { return };
        let skill_id = id.to_string();
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.delete_skill(&skill_id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => {
                        set_status(&window, format!("Deleted skill {skill_id}."));
                        run_refresh_gov_skills(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- MCP Servers Governance
    gov.on_refresh_gov_mcp(|| {
        if let Some(w) = crate::window() {
            run_refresh_gov_mcp(&w);
        }
    });
    gov.on_filter_gov_mcp(|| {
        if let Some(w) = crate::window() {
            sync_mcp_model(&w);
        }
    });
    gov.on_edit_gov_mcp(|id| {
        let Some(window) = crate::window() else { return };
        let target = id.to_string();
        let found = STATE.with(|s| {
            s.borrow()
                .gov_mcp_servers
                .iter()
                .find(|srv| srv.id == target)
                .cloned()
        });
        if let Some(srv) = found {
            let g = window.global::<OrgGovBridge>();
            g.set_mcp_edit_id(srv.id.clone().into());
            g.set_mcp_id(srv.id.into());
            g.set_mcp_name(srv.name.into());
            g.set_mcp_description(srv.description.into());
            g.set_mcp_transport(srv.transport.into());
            g.set_mcp_url(srv.url.unwrap_or_default().into());
            g.set_mcp_command(srv.command.unwrap_or_default().into());
            g.set_mcp_scope(srv.scope.into());
            g.set_mcp_policy(srv.policy.into());
            g.set_mcp_auth_mode(srv.auth_mode.into());
            g.set_mcp_enabled(srv.enabled);
            g.set_mcp_allowed_tools(srv.allowed_tools.join(", ").into());
            g.set_mcp_approval_tools(srv.requires_approval_tools.join(", ").into());
            g.set_mcp_auth_header(SharedString::new());
        }
    });
    gov.on_clear_mcp_form(|| {
        if let Some(window) = crate::window() {
            let g = window.global::<OrgGovBridge>();
            g.set_mcp_edit_id(SharedString::new());
            g.set_mcp_id(SharedString::new());
            g.set_mcp_name(SharedString::new());
            g.set_mcp_description(SharedString::new());
            g.set_mcp_transport("streamable_http".into());
            g.set_mcp_url(SharedString::new());
            g.set_mcp_command(SharedString::new());
            g.set_mcp_scope("org".into());
            g.set_mcp_policy("approved".into());
            g.set_mcp_auth_mode("obo_entra".into());
            g.set_mcp_enabled(true);
            g.set_mcp_allowed_tools(SharedString::new());
            g.set_mcp_approval_tools(SharedString::new());
            g.set_mcp_auth_header(SharedString::new());
        }
    });
    gov.on_save_gov_mcp(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else { return };
        let g = window.global::<OrgGovBridge>();
        let edit_id = g.get_mcp_edit_id().to_string();
        let id = g.get_mcp_id().to_string();
        let name = g.get_mcp_name().to_string();
        if id.trim().is_empty() || name.trim().is_empty() {
            set_error(&window, "Enter MCP server ID and display name.");
            return;
        }
        let mut upstream_headers = BTreeMap::new();
        let auth_hdr = g.get_mcp_auth_header().to_string();
        if !auth_hdr.trim().is_empty() {
            upstream_headers.insert("Authorization".to_owned(), auth_hdr.trim().to_owned());
        }
        let req = OrgRegisterMcpServer {
            id: id.clone(),
            name,
            description: g.get_mcp_description().to_string(),
            transport: g.get_mcp_transport().to_string(),
            url: {
                let u = g.get_mcp_url().to_string();
                (!u.trim().is_empty()).then_some(u)
            },
            command: {
                let c = g.get_mcp_command().to_string();
                (!c.trim().is_empty()).then_some(c)
            },
            args: Vec::new(),
            scope: g.get_mcp_scope().to_string(),
            policy: g.get_mcp_policy().to_string(),
            auth_mode: g.get_mcp_auth_mode().to_string(),
            enabled: g.get_mcp_enabled(),
            allowed_tools: split_csv(&g.get_mcp_allowed_tools()),
            requires_approval_tools: split_csv(&g.get_mcp_approval_tools()),
            upstream_headers,
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = if !edit_id.trim().is_empty() {
                client.update_mcp_server(&edit_id, &req).await
            } else {
                client.register_mcp_server(&req).await
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(srv) => {
                        window.global::<OrgGovBridge>().invoke_clear_mcp_form();
                        set_status(&window, format!("Saved MCP server {} ({}).", srv.name, srv.scope));
                        run_refresh_gov_mcp(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });
    gov.on_delete_gov_mcp(|id| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else { return };
        let srv_id = id.to_string();
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.delete_mcp_server(&srv_id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => {
                        set_status(&window, format!("Deleted MCP server {srv_id}."));
                        run_refresh_gov_mcp(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- Model Routing
    gov.on_load_routing(|| {
        if let Some(w) = crate::window() {
            run_load_routing(&w);
        }
    });
    gov.on_reset_default_profiles(|| {
        if let Some(window) = crate::window() {
            STATE.with(|s| {
                s.borrow_mut().routing_profiles = gov_presenter::default_routing_profiles();
            });
            sync_routing_profiles_model(&window);
        }
    });
    gov.on_edit_routing_profile(|id| {
        let Some(window) = crate::window() else { return };
        let target = id.to_string();
        let found = STATE.with(|s| {
            s.borrow()
                .routing_profiles
                .iter()
                .find(|p| p.id == target)
                .cloned()
        });
        if let Some(p) = found {
            let g = window.global::<OrgGovBridge>();
            g.set_prof_id(p.id.into());
            g.set_prof_label(p.label.into());
            g.set_prof_description(p.description.into());
            g.set_prof_upstream(p.upstream_model.unwrap_or_default().into());
            g.set_prof_default(p.default);
            g.set_prof_local_only(p.local_only);
        }
    });
    gov.on_upsert_routing_profile(|| {
        let Some(window) = crate::window() else { return };
        let g = window.global::<OrgGovBridge>();
        let id = g.get_prof_id().trim().to_owned();
        if id.is_empty() {
            set_error(&window, "Enter a routing profile ID (e.g. pod-standard).");
            return;
        }
        let label_raw = g.get_prof_label().trim().to_owned();
        let label = if label_raw.is_empty() { id.clone() } else { label_raw };
        let upstream_raw = g.get_prof_upstream().trim().to_owned();
        let next = RoutingProfile {
            id: id.clone(),
            label,
            description: g.get_prof_description().trim().to_owned(),
            default: g.get_prof_default(),
            local_only: g.get_prof_local_only(),
            upstream_model: (!upstream_raw.is_empty()).then_some(upstream_raw),
        };
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            if next.default {
                for p in &mut st.routing_profiles {
                    p.default = false;
                }
            }
            if let Some(slot) = st.routing_profiles.iter_mut().find(|p| p.id == id) {
                *slot = next;
            } else {
                st.routing_profiles.push(next);
            }
        });
        g.set_prof_id(SharedString::new());
        g.set_prof_label(SharedString::new());
        g.set_prof_description(SharedString::new());
        g.set_prof_upstream(SharedString::new());
        g.set_prof_default(false);
        g.set_prof_local_only(false);
        sync_routing_profiles_model(&window);
    });
    gov.on_remove_routing_profile(|id| {
        if let Some(window) = crate::window() {
            let target = id.to_string();
            STATE.with(|s| s.borrow_mut().routing_profiles.retain(|p| p.id != target));
            sync_routing_profiles_model(&window);
        }
    });
    gov.on_save_routing(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else { return };
        let g = window.global::<OrgGovBridge>();
        let scope = g.get_routing_scope().to_string();
        let group_slug = g.get_routing_group_slug().to_string();
        if scope == "group" && group_slug.trim().is_empty() {
            set_error(&window, "Enter a group slug before saving group routing.");
            return;
        }
        let fallback = g.get_routing_dlp_fallback().trim().to_owned();
        let profiles = STATE.with(|s| s.borrow().routing_profiles.clone());
        let policy = OrgRoutingPolicy {
            managed_mode: g.get_routing_managed_mode(),
            gateway_url: g.get_routing_gateway_url().trim().to_owned(),
            allow_raw_models: g.get_routing_allow_raw_models(),
            dlp_fallback_profile: (!fallback.is_empty()).then_some(fallback),
            profiles,
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = if scope == "group" {
                client.set_group_routing(&group_slug, &policy).await
            } else {
                client.set_org_routing(&policy).await
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(saved) => {
                        STATE.with(|s| s.borrow_mut().routing_profiles = saved.profiles);
                        sync_routing_profiles_model(&window);
                        set_status(&window, "Model routing policy saved.");
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    // ---- Managed Hosts Admin Registry
    gov.on_refresh_managed_hosts(|| {
        if let Some(w) = crate::window() {
            run_refresh_managed_hosts(&w);
        }
    });
    gov.on_create_managed_host(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else { return };
        let g = window.global::<OrgGovBridge>();
        let host_name = g.get_mh_name().trim().to_owned();
        let host_url = g.get_mh_url().trim().to_owned();
        if host_name.is_empty() || host_url.is_empty() {
            set_error(&window, "Enter both Managed Host name and HTTPS URL.");
            return;
        }
        let user_id = g.get_mh_user_id().trim().to_owned();
        let group_slug = g.get_mh_group_slug().trim().to_owned();
        let token = g.get_mh_token().trim().to_owned();
        let req = OrgCreateManagedHost {
            user_id: (!user_id.is_empty()).then_some(user_id),
            group_slug: (!group_slug.is_empty()).then_some(group_slug),
            host_name,
            host_url,
            host_token: (!token.is_empty()).then_some(token),
            host_mode: "managed".to_owned(),
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.create_managed_host(&req).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(mh) => {
                        let g = window.global::<OrgGovBridge>();
                        g.set_mh_name(SharedString::new());
                        g.set_mh_url(SharedString::new());
                        g.set_mh_user_id(SharedString::new());
                        g.set_mh_group_slug(SharedString::new());
                        g.set_mh_token(SharedString::new());
                        set_status(&window, format!("Registered managed host {}.", mh.host_name));
                        run_refresh_managed_hosts(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });
    gov.on_delete_managed_host(|id| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else { return };
        let mh_id = id.to_string();
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.delete_managed_host(&mh_id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => {
                        set_status(&window, format!("Removed managed host {mh_id}."));
                        run_refresh_managed_hosts(&window);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });
}
