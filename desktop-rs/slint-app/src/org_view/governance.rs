//! Organization groups, signed policy bundles, skills, MCP registry, approvals, and audit log.

use std::collections::BTreeMap;

use clarp_core::org_client::{
    OrgBundleFetch, OrgGroupPolicyInput, OrgPolicyInput, OrgPolicyRule, OrgRegisterMcpServer,
};
use serde_json::{Value, json};
use slint::{ComponentHandle, SharedString};

use crate::{
    AppWindow, OrgApprovalItem, OrgAuditRow, OrgBridge, OrgDirectoryUserItem, OrgMcpServerItem,
    OrgSkillItem, model_sync,
};

use super::{
    STATE, apply_bundle_to_bridge, apply_profile_to_bridge, current_client, set_busy,
    set_error, set_status, short_hash, split_csv,
};

pub(super) fn run_refresh_policies(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    let generation = super::console::epoch();
    set_busy(window, true);
    runtime.spawn(async move {
        let me_res = client.me().await;
        let users_res = client.list_users().await;
        let skills_res = client.list_skills().await;
        let bundle_res = client.get_bundle(None).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            let bridge = window.global::<OrgBridge>();
            if generation != super::console::epoch() { return; }
            match me_res {
                Ok(profile) => apply_profile_to_bridge(&window, &profile),
                Err(_) => {
                    super::console::denied(&window);
                    return;
                }
            }
            if generation != super::console::epoch() { set_busy(&window, false); return; }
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
                let rows: Vec<OrgSkillItem> = clarp_presenter::org::project_skills(skills)
                    .into_iter()
                    .map(|sk| OrgSkillItem {
                        name: sk.name.into(),
                        version: sk.version.into(),
                        scope: sk.scope.into(),
                        sha_short: sk.sha_short.into(),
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

pub(super) fn run_refresh_mcp(window: &AppWindow) {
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
                    let rows: Vec<OrgMcpServerItem> =
                        clarp_presenter::org::project_mcp_servers(servers)
                            .into_iter()
                            .map(|s| OrgMcpServerItem {
                                id: s.id.into(),
                                name: s.name.into(),
                                transport: s.transport.into(),
                                endpoint_label: s.endpoint_label.into(),
                                scope: s.scope.into(),
                                policy: s.policy.into(),
                                approval_tools: s.approval_tools.into(),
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
                let rows: Vec<OrgApprovalItem> =
                    clarp_presenter::org::project_approvals(approvals)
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

pub(super) fn run_refresh_audit(window: &AppWindow) {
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
                    let rows: Vec<OrgAuditRow> = clarp_presenter::org::project_audit_rows(entries)
                        .into_iter()
                        .map(|e| OrgAuditRow {
                            seq: e.seq,
                            time_label: e.time_label.into(),
                            member: e.member.into(),
                            action: e.action.into(),
                            resource: e.resource.into(),
                            outcome: e.outcome.into(),
                            hash_short: e.hash_short.into(),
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


pub(super) fn wire(bridge: &OrgBridge<'_>) {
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
            description: String::new(),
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
            auth_mode: "none".to_owned(),
            enabled: true,
            allowed_tools: Vec::new(),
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
