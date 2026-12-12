//! "Add Managed Host" flow (Organization surface & Connection/Host dialog):
//! 1. Normalizes org domain/URL and fetches `GET /.well-known/pod-org.json`
//! 2. Uses existing Org session OR launches OIDC/PKCE loopback sign-in
//! 3. Calls `POST /v1/me/host` to provision the user's assigned Managed Host
//! 4. Connects Desktop to the provisioned Host with `host_mode = "managed"`

use std::rc::Rc;
use std::time::Duration;

use clarp_core::org_client::{
    self, OrgDiscovery, ProvisionedManagedHost, pkce_s256_challenge, sign_in_target,
};
use clarp_net::org::OrgHttpClient;
use clarp_net::org_callback::BrowserCallback;
use slint::ComponentHandle;
use url::Url;

use crate::{App, AppWindow, ConnectionBridge, OrgBridge, OrgGovBridge, pump_now};

use super::auth::save_auth_session;
use super::{STATE, WorkspaceEntry, set_error, set_status, show_workspace};

// The UI thread owns the current stage. Aborting a task alone is insufficient:
// it may already have queued a callback on the event loop.
fn is_current(id: uuid::Uuid) -> bool {
    STATE.with(|s| s.borrow().managed_login.as_ref().is_some_and(|entry| entry.0 == id))
}

fn track(id: uuid::Uuid, task: tokio::task::JoinHandle<()>) {
    STATE.with(|s| s.borrow_mut().managed_login = Some((id, task)));
}

pub fn cancel_managed_login(window: &AppWindow) {
    if let Some((_, task)) = STATE.with(|s| s.borrow_mut().managed_login.take()) {
        task.abort();
        set_managed_busy(window, false);
        window.global::<OrgGovBridge>().set_managed_host_status("".into());
    }
}

fn set_managed_busy(window: &AppWindow, busy: bool) {
    let gov = window.global::<OrgGovBridge>();
    gov.set_managed_host_busy(busy);
    if busy { gov.set_managed_host_unassigned(false); }
}

fn set_managed_status(window: &AppWindow, msg: impl Into<String>) {
    STATE.with(|s| s.borrow_mut().managed_login = None);
    let text = msg.into();
    let gov = window.global::<OrgGovBridge>();
    gov.set_managed_host_busy(false);
    gov.set_managed_host_status(text.clone().into());
    set_status(window, text);
}

fn set_managed_error(window: &AppWindow, msg: impl Into<String>) {
    STATE.with(|s| s.borrow_mut().managed_login = None);
    let text = msg.into();
    let gov = window.global::<OrgGovBridge>();
    gov.set_managed_host_busy(false);
    gov.set_managed_host_status(text.clone().into());
    if *crate::app().map(|a| a.overlay.borrow().clone()).unwrap_or_default() == *"connection" {
        window.global::<ConnectionBridge>().set_dialog_error(text.clone().into());
    }
    set_error(window, text);
}

// A preview must never change the server or role of an active session.
// Only a successful login commits a different organization.
fn apply_discovery(window: &AppWindow, disc: &OrgDiscovery) {
    let gov = window.global::<OrgGovBridge>();
    gov.set_discovered_org_name(disc.org_name.clone().into());
    gov.set_discovered_managed_mode(disc.managed_mode);
    gov.set_discovered_oidc_enabled(disc.oidc_enabled);
    let profiles_summary = if disc.routing_profiles.is_empty() {
        String::new()
    } else {
        let labels: Vec<&str> = disc.routing_profiles.iter().map(|p| p.label.as_str()).collect();
        // i18n: Organization login, available routing profiles. {} is the list.
        clarp_core::tr!("Routing profiles · {}", labels.join(" · "))
    };
    gov.set_discovered_profiles_summary(profiles_summary.into());
}

fn connect_provisioned_host(app: &Rc<App>, window: &AppWindow, prov: ProvisionedManagedHost) {
    if prov.host_url.trim().is_empty() || prov.session_token.trim().is_empty() {
        // i18n: Managed sign-in, administrator has not assigned a usable Host.
        set_managed_error(window, clarp_core::tr!("No Host is available for this account. Contact your administrator."));
        return;
    }
    let display_name = if prov.host_name.trim().is_empty() {
        prov.org_name.clone()
    } else {
        prov.host_name.clone()
    };
    app.engine.borrow_mut().connect_managed_host(
        &prov.host_url,
        &prov.session_token,
        &display_name,
        &prov.org_name,
    );
    pump_now(app);
    crate::commands::close_overlay(app, window);
    if window.get_surface() == "organization" {
        window.set_surface("chats".into());
        super::clear_if_hidden(window);
    }
    set_managed_status(
        window,
        // i18n: Managed sign-in, a connection is starting. The values are the Host and organization names.
        clarp_core::tr!("Connecting to {} ({})…", display_name, prov.org_name),
    );
}

fn show_unassigned_workspace(app: &Rc<App>, window: &AppWindow, entry: WorkspaceEntry) {
    STATE.with(|s| s.borrow_mut().managed_login = None);
    let gov = window.global::<OrgGovBridge>();
    gov.set_managed_host_busy(false);
    gov.set_managed_host_unassigned(true);
    // i18n: A signed-in member has workspace access but no assigned Host.
    let message = clarp_core::tr!("No Host is assigned yet. You can use rooms or ask your administrator for a Host.");
    gov.set_managed_host_status(message.into());
    let bridge = window.global::<OrgBridge>();
    // A fresh login cleared the old account's errors. Its own profile
    // refresh may already have failed while we waited for assignment.
    if matches!(entry, WorkspaceEntry::Restore) {
        bridge.set_error_message(Default::default());
    }
    bridge.set_active_tab("connect".into());
    if window.get_overlay() == "connection" {
        window.global::<ConnectionBridge>().set_dialog_error(Default::default());
        crate::commands::close_overlay(app, window);
    }
    if window.get_surface() != "organization" {
        show_workspace(app, window, entry);
    }
}

/// Runs `POST /v1/me/host` with `client` and connects Desktop to the provisioned Managed Host.
fn spawn_provision(
    window: &AppWindow,
    runtime: tokio::runtime::Handle,
    client: OrgHttpClient,
    entry: WorkspaceEntry,
) {
    set_managed_busy(window, true);
    // i18n: Managed sign-in, waiting for an assigned Host.
    let status = clarp_core::tr!("Connecting to your assigned Host…");
    window.global::<OrgGovBridge>().set_managed_host_status(status.into());
    let id = uuid::Uuid::new_v4();
    let task = runtime.spawn(async move {
        let res = client.managed_host_assignment().await;
        let _ = slint::invoke_from_event_loop(move || {
            if !is_current(id) { return; }
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            match res {
                Ok(Some(prov)) => connect_provisioned_host(&app, &window, prov),
                Ok(None) => show_unassigned_workspace(&app, &window, entry),
                Err(err) => set_managed_error(&window, err),
            }
        });
    });
    track(id, task);
}

/// Launches OIDC/PKCE sign-in against `base_url` and, on completion, saves the
/// Org session and automatically calls `POST /v1/me/host` when `provision_after` is true.
pub(super) fn run_oidc_login(window: &AppWindow, base_url: String, provision_after: bool) {
    let Some(app) = crate::app() else { return };
    let runtime = app.engine.borrow().runtime();
    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let challenge = pkce_s256_challenge(&verifier);
    let client = OrgHttpClient::new(base_url.clone(), "");

    set_managed_busy(window, true);
    // i18n: Organization sign-in, prompts the member to complete browser authentication.
    let status = clarp_core::tr!("Continue in your browser, then return to Pod.");
    window.global::<OrgGovBridge>().set_managed_host_status(status.into());

    let id = uuid::Uuid::new_v4();
    let task = runtime.spawn(async move {
        let session_res = async {
            let callback = BrowserCallback::bind().await?;
            let start = client.oidc_start(&callback.redirect_uri()?, &challenge, "Pod Desktop").await?;
            let auth_url = Url::parse(&start.authorization_url)
                // i18n: Organization sign-in, server did not return a valid sign-in URL.
                .map_err(|_| clarp_core::tr!("Check your organization’s sign-in address and try again."))?;
            if start.state.trim().is_empty() || auth_url.scheme() != "https" || !auth_url.has_host()
                || !auth_url.username().is_empty() || auth_url.password().is_some()
            {
                // i18n: Organization sign-in, server did not return a valid sign-in URL.
                return Err(clarp_core::tr!("Check your organization’s sign-in address and try again."));
            }
            slint::invoke_from_event_loop(move || {
                if is_current(id) {
                    crate::open_link(auth_url.as_str());
                }
            })
                // i18n: Organization sign-in, the request to open the browser failed.
                .map_err(|_| clarp_core::tr!("Could not open the browser."))?;
            let code = tokio::time::timeout(Duration::from_secs(180), callback.receive(&start.state))
                .await
                // i18n: Organization sign-in, browser did not return in time.
                .map_err(|_| clarp_core::tr!("Sign-in timed out. Try again."))??;
            client.oidc_callback(&start.state, &code, &verifier).await
        }.await;
        let _ = slint::invoke_from_event_loop(move || {
            if !is_current(id) { return; }
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            match session_res {
                Ok(session) => {
                    STATE.with(|s| {
                        s.borrow_mut()
                            .config
                            .switch_base_url(&base_url, app.engine.borrow_mut().settings_mut());
                    });
                    window.global::<OrgBridge>().set_server_url(base_url.clone().into());
                    let token = session.access_token.clone();
                    // i18n: Organization sign-in, successful single sign-on.
                    let notice = clarp_core::tr!("Signed in with SSO.");
                    save_auth_session(&window, session, &notice);
                    if provision_after {
                        let authed = OrgHttpClient::new(base_url, token);
                        let rt = app.engine.borrow().runtime();
                        spawn_provision(&window, rt, authed, WorkspaceEntry::FreshLogin);
                    } else if window.get_surface() != "organization" {
                        crate::commands::close_overlay(&app, &window);
                        show_workspace(&app, &window, WorkspaceEntry::FreshLogin);
                    }
                }
                Err(err) => set_managed_error(&window, err),
            }
        });
    });
    track(id, task);
}

/// Runs the complete Add Managed Host flow:
/// `GET /.well-known/pod-org.json` -> existing session or OIDC -> `POST /v1/me/host` -> connect.
pub(super) fn run_discover_and_add(window: &AppWindow, raw_domain: &str) {
    if window.global::<OrgGovBridge>().get_managed_host_busy() { return; }
    let Some(target) = sign_in_target(raw_domain, true) else {
        // i18n: Managed Host setup, invalid address.
        set_managed_error(window, clarp_core::tr!("Enter your organization domain or URL."));
        return;
    };
    let base_url = target.base_url;
    if !target.add_host {
        run_oidc_login(window, base_url, false);
        return;
    }
    let Some(app) = crate::app() else { return };
    let runtime = app.engine.borrow().runtime();
    let existing_token = STATE.with(|s| {
        let cfg = &s.borrow().config;
        if org_client::normalize_org_base_url(&cfg.base_url) == base_url && cfg.has_session() {
            Some(cfg.access_token.clone())
        } else {
            None
        }
    });

    set_managed_busy(window, true);
    // i18n: Organization discovery, {} is the address the user entered.
    let status = clarp_core::tr!("Looking up {}…", base_url);
    window.global::<OrgGovBridge>().set_managed_host_status(status.into());

    let client = OrgHttpClient::new(base_url.clone(), "");
    let id = uuid::Uuid::new_v4();
    let task = runtime.spawn(async move {
        let res = client.discover_org().await;
        let _ = slint::invoke_from_event_loop(move || {
            if !is_current(id) { return; }
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            match res {
                Ok(disc) => {
                    apply_discovery(&window, &disc);
                    if let Some(token) = existing_token {
                        let authed = OrgHttpClient::new(base_url, token);
                        let rt = app.engine.borrow().runtime();
                        spawn_provision(&window, rt, authed, WorkspaceEntry::Restore);
                    } else if disc.oidc_enabled {
                        run_oidc_login(&window, base_url, true);
                    } else {
                        if window.get_surface() != "organization" {
                            crate::commands::close_overlay(&app, &window);
                            super::open(&app, &window);
                        }
                        let bridge = window.global::<OrgBridge>();
                        let message = if bridge.get_signed_in() {
                            // i18n: Managed Host setup, another organization is active.
                            clarp_core::tr!("Sign out before joining a different organization.")
                        } else {
                            bridge.set_server_url(base_url.into());
                            // i18n: Managed Host setup, no browser sign-in is available. {} is the organization.
                            clarp_core::tr!("{} uses invitations. Enter your invite below, then connect your managed Host.", disc.org_name)
                        };
                        set_managed_status(&window, message);
                    }
                }
                Err(err) => set_managed_error(&window, err),
            }
        });
    });
    track(id, task);
}

/// Entrypoint from the Connection / Host dialog (`ConnectionBridge.add-managed-host`).
pub fn add_managed_host_from_connection(app: &Rc<App>, window: &AppWindow, domain: &str) {
    if window.global::<OrgGovBridge>().get_managed_host_busy() { return; }
    window.global::<ConnectionBridge>().set_dialog_error("".into());
    window.global::<OrgGovBridge>().set_managed_domain(domain.into());
    // Ensure OrgConfig is loaded in STATE so an active Org session can be reused directly.
    let cfg = org_client::OrgConfig::load(app.engine.borrow().settings());
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.config.base_url.is_empty() && !cfg.base_url.is_empty() {
            st.config = cfg;
        }
    });
    run_discover_and_add(window, domain);
}

pub(super) fn wire(gov: &OrgGovBridge<'_>) {
    gov.on_cancel_managed_login(|| {
        if let Some(window) = crate::window() {
            cancel_managed_login(&window);
        }
    });
    gov.on_discover_and_add_managed_host(|domain| {
        if let Some(window) = crate::window() {
            run_discover_and_add(&window, &domain);
        }
    });

    gov.on_provision_managed_host(|| {
        let Some(window) = crate::window() else { return };
        if window.global::<OrgGovBridge>().get_managed_host_busy() { return; }
        let Some((runtime, client, cfg)) = super::current_client(&window) else {
            return;
        };
        if !cfg.has_session() {
            // i18n: Add Managed Host, no existing session.
            set_managed_error(&window, clarp_core::tr!("Sign in to your organization first."));
            return;
        }
        spawn_provision(&window, runtime, client, WorkspaceEntry::Restore);
    });

    gov.on_start_oidc_login(|| {
        let Some(window) = crate::window() else { return };
        let gov = window.global::<OrgGovBridge>();
        if gov.get_managed_host_busy() { return; }
        let raw = window.global::<OrgBridge>().get_server_url();
        let Some(target) = sign_in_target(&raw, false) else {
            // i18n: Organization sign-in, invalid address.
            set_managed_error(&window, clarp_core::tr!("Enter your organization domain or URL."));
            return;
        };
        if target.add_host {
            run_discover_and_add(&window, &target.base_url);
        } else {
            run_oidc_login(&window, target.base_url, false);
        }
    });
}
