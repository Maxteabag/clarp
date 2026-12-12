//! Organization connection health, auth/bootstrap/invite/device/runner, OIDC, and SCIM callbacks.

use clarp_core::org_client::{self, OrgOidcConfig};
use slint::{ComponentHandle, SharedString};

use crate::{AppWindow, OrgBridge, OrgScimUserItem, model_sync};

use super::{
    STATE, apply_profile_to_bridge, current_client, format_role_map, parse_role_map,
    persist_org_secrets, remove_org_secrets, set_busy, set_error, set_status, split_csv,
    sync_config_to_bridge,
};
use super::rooms::stop_room_stream;
use super::console;

// ---- Async actions

pub(super) fn run_check_health(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    set_busy(window, true);
    let generation = console::epoch();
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
            if console::epoch() != generation { return; }
            match health_res {
                Ok(h) => {
                    let bridge = window.global::<OrgBridge>();
                    if !cfg.org_id.is_empty() && cfg.org_id != h.org_id {
                        console::reset(&window);
                    }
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
                            // i18n: Organization, next steps for a signed-in member
                            set_status(&window, clarp_core::tr!("Connected to {}. Open Rooms or Agents to start chatting.", h.org_name));
                        }
                        Some(Err(_)) => {
                            console::denied(&window);
                        }
                        None => {
                            // i18n: Organization, address check confirms which team answered
                            set_status(&window, clarp_core::tr!("Found {}. Check the team name before joining.", h.org_name));
                        }
                    }
                }
                Err(_) => {
                    window.global::<OrgBridge>().set_server_healthy(false);
                    // i18n: Organization, the address check did not reach the team
                    set_error(&window, clarp_core::tr!("Check your team’s address and your connection, then try again."));
                }
            }
        });
    });
}

pub(super) fn save_auth_session(window: &AppWindow, session: org_client::OrgAuthSession, notice: &str) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.config.user_id != session.user.id {
            st.config.scim_token.clear();
        }
        st.config.access_token = session.access_token.clone();
        st.config.refresh_token = session.refresh_token.clone();
        st.config.device_id = session.device_id.clone();
        st.config.user_id = session.user.id.clone();
        st.config.role = session.user.role.clone();
        if let Some(app) = crate::app() {
            st.config.save(app.engine.borrow_mut().settings_mut());
            persist_org_secrets(&app, &st.config);
        }
        sync_config_to_bridge(window, &st.config);
    });
    apply_profile_to_bridge(window, &session.user);
    set_status(window, notice);
    run_check_health(window);
}


pub(super) fn wire(bridge: &OrgBridge<'_>) {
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
            // i18n: Organization, no saved access to renew
            set_error(&window, clarp_core::tr!("Sign in again to renew access."));
            return;
        }
        set_busy(&window, true);
        let rt = cfg.refresh_token.clone();
        let generation = console::epoch();
        runtime.spawn(async move {
            let res = client.refresh(&rt).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if generation != console::epoch() { return; }
                match res {
                    Ok(rotated) => {
                        STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            st.config.access_token = rotated.access_token;
                            st.config.refresh_token = rotated.refresh_token;
                            if let Some(app) = crate::app() {
                                st.config.save(app.engine.borrow_mut().settings_mut());
                                persist_org_secrets(&app, &st.config);
                            }
                            sync_config_to_bridge(&window, &st.config);
                        });
                        // i18n: Organization, sign-in renewal succeeded
                        set_status(&window, clarp_core::tr!("Access renewed."));
                        run_check_health(&window);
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
        let generation = console::epoch();
        runtime.spawn(async move {
            let res = client.revoke_device(&dev_id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if generation != console::epoch() { return; }
                match res {
                    Ok(()) => {
                        stop_room_stream();
                        STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            let prev_base = st.config.effective_base_url();
                            if let Some(app) = crate::app() {
                                st.config.clear_auth(app.engine.borrow_mut().settings_mut());
                                remove_org_secrets(&app, &prev_base);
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
            let prev_base = st.config.effective_base_url();
            if let Some(app) = crate::app() {
                st.config.clear_auth(app.engine.borrow_mut().settings_mut());
                remove_org_secrets(&app, &prev_base);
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
            // i18n: Organization, required fields for a new owner
            set_error(&window, clarp_core::tr!("Enter the setup key, name and email."));
            return;
        }
        set_busy(&window, true);
        let generation = console::epoch();
        runtime.spawn(async move {
            let dev = if device.trim().is_empty() {
                "Pod Desktop"
            } else {
                device.trim()
            };
            let res = client.bootstrap(&token, &name, &email, dev, None).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if generation != console::epoch() { return; }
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

    bridge.on_invite_preview(|input, address| {
        match invitation(&input, &address) {
            // i18n: Organization, destination preview before sharing a private invitation code
            Ok((_, target)) => clarp_core::tr!("Join at {}", target).into(),
            Err(message) => message.into(),
        }
    });
    bridge.on_submit_join(|| {
        let Some(window) = crate::window() else { return };
        let b = window.global::<OrgBridge>();
        if b.get_busy() {
            return;
        }
        let device = b.get_join_device().to_string();
        let (parsed, target_url) = match invitation(&b.get_join_input(), &b.get_server_url()) {
            Ok(invite) => invite,
            Err(message) => {
                set_error(&window, message);
                return;
            }
        };
        let Some(app) = crate::app() else { return };
        let runtime = app.engine.borrow().runtime();
        // Use an unauthenticated client for invite redemption and do not overwrite
        // active org base_url or leak old org tokens before join_invite succeeds.
        let client = clarp_net::org::OrgHttpClient::new(target_url.clone(), "");
        b.set_error_message(SharedString::new());
        set_busy(&window, true);
        let generation = console::epoch();
        runtime.spawn(async move {
            let dev = if device.trim().is_empty() {
                "Pod Desktop"
            } else {
                device.trim()
            };
            let res = client.join_invite(&parsed.code, dev, None).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if generation != console::epoch() { return; }
                match res {
                    Ok(session) if !session.access_token.is_empty() && !session.user.id.is_empty() => {
                        if let Some(app) = crate::app() {
                            STATE.with(|s| {
                                let mut st = s.borrow_mut();
                                st.config.switch_base_url(
                                    &target_url,
                                    app.engine.borrow_mut().settings_mut(),
                                );
                            });
                        }
                        let bridge = window.global::<OrgBridge>();
                        bridge.set_server_url(target_url.into());
                        bridge.set_join_input(SharedString::new());
                        // i18n: Organization, success after redeeming an invitation
                        save_auth_session(&window, session, &clarp_core::tr!("You’ve joined your team."));
                    }
                    // i18n: Invite redemption, no confirmed membership and no automatic repeat
                    Ok(_) | Err(_) => set_error(&window, clarp_core::tr!("We couldn’t confirm your invitation. Check your connection or ask your team for a new link.")),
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
        let generation = console::epoch();
        runtime.spawn(async move {
            let res = client.create_scim_token().await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if generation != console::epoch() { return; }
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
                                persist_org_secrets(&app, &st.config);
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
        let generation = console::epoch();
        runtime.spawn(async move {
            let res = client.scim_list_users(&scim_tok).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if generation != console::epoch() { return; }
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

}

// Preview and submit must agree. A pasted link with a broken destination
// must never silently send its code to the last organization instead.
fn invitation(input: &str, address: &str) -> Result<(org_client::OrgJoinLink, String), String> {
    let raw = input.trim();
    let parsed = org_client::parse_org_join_link(raw);
    if parsed.code.is_empty() || (raw.contains("://") && parsed.code == raw) {
        // i18n: Organization, the pasted value is incomplete or for a different purpose
        return Err(clarp_core::tr!("Check the invite link or ask your team for a new one."));
    }
    if url::Url::parse(raw).is_ok_and(|link| {
        let destinations = link.query_pairs().filter(|(key, _)| {
            matches!(key.as_ref(), "url" | "org_url" | "server" | "base_url" | "baseUrl")
        }).count();
        destinations > 1 || (destinations == 1 && parsed.server_url.is_none())
    }) {
        // i18n: Organization, invitation contains an unusable destination
        return Err(clarp_core::tr!("Ask your team for a link with a valid address."));
    }
    let target = parsed.server_url.clone().unwrap_or_else(|| org_client::normalize_org_base_url(address));
    if !url::Url::parse(&target).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some()
            && u.username().is_empty() && u.password().is_none()
            && u.query().is_none() && u.fragment().is_none()
    }) {
        // i18n: Organization, the invitation code needs a separate address
        return Err(clarp_core::tr!("Enter your team’s full address below, including https://."));
    }
    Ok((parsed, target))
}

#[cfg(test)]
mod invite_tests {
    use super::invitation;

    #[test]
    fn invite_preview_uses_the_same_destination_as_join() {
        let old = "https://old.example";
        for scheme in ["pod", "clarp"] {
            let link = format!("{scheme}://org-join?code=a%2Bb&url=https%3A%2F%2Fteam.example%2F");
            let (invite, target) = invitation(&link, old).unwrap();
            assert_eq!(invite.code, "a+b");
            assert_eq!(target, "https://team.example");
        }
        assert_eq!(invitation(" 1234 ", old).unwrap().1, old);
        for bad in ["pod://org-join?code=1234&url=https://old.example&server=https://new.example",
                    "pod://pair?code=1234", "pod://org-join?code=1234&url=file:///secret",
                    "pod://org-join?url=https://team.example", "pod://org-join?code=1234&url="] {
            assert!(invitation(bad, old).is_err());
        }
        assert!(invitation("1234", "").is_err());
    }
}
