//! "Add Managed Host" flow (Organization surface & Connection/Host dialog):
//! 1. Normalizes org domain/URL and fetches `GET /.well-known/pod-org.json`
//! 2. Uses existing Org session OR launches OIDC/PKCE loopback sign-in
//! 3. Calls `POST /v1/me/host` to provision the user's assigned Managed Host
//! 4. Connects Desktop to the provisioned Host with `host_mode = "managed"`

use std::rc::Rc;
use std::time::Duration;

use clarp_core::org_client::{
    self, OrgDiscovery, ProvisionedManagedHost, normalize_org_domain_or_url, pkce_s256_challenge,
};
use clarp_net::org::OrgHttpClient;
use clarp_net::org_callback::BrowserCallback;
use slint::ComponentHandle;
use url::Url;

use crate::{App, AppWindow, ConnectionBridge, OrgBridge, OrgGovBridge, pump_now};

use super::auth::save_auth_session;
use super::{STATE, set_error, set_status};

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
    window.global::<OrgGovBridge>().set_managed_host_busy(busy);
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

fn apply_discovery(window: &AppWindow, base_url: &str, disc: &OrgDiscovery) {
    let gov = window.global::<OrgGovBridge>();
    gov.set_discovered_org_name(disc.org_name.clone().into());
    gov.set_discovered_managed_mode(disc.managed_mode);
    gov.set_discovered_oidc_enabled(disc.oidc_enabled);
    let profiles_summary = if disc.routing_profiles.is_empty() {
        String::new()
    } else {
        let labels: Vec<&str> = disc.routing_profiles.iter().map(|p| p.label.as_str()).collect();
        format!("Routing profiles: {}", labels.join(" · "))
    };
    gov.set_discovered_profiles_summary(profiles_summary.into());

    let bridge = window.global::<OrgBridge>();
    if !base_url.is_empty() {
        bridge.set_server_url(base_url.into());
    }
    if !disc.org_name.is_empty() {
        bridge.set_org_name(disc.org_name.clone().into());
    }
    if !disc.org_id.is_empty() {
        bridge.set_org_id(disc.org_id.clone().into());
    }
    if !disc.org_public_key.is_empty() {
        bridge.set_org_public_key(disc.org_public_key.clone().into());
    }
}

fn connect_provisioned_host(app: &Rc<App>, window: &AppWindow, prov: ProvisionedManagedHost) {
    if prov.host_url.trim().is_empty() || prov.session_token.trim().is_empty() {
        set_managed_error(window, "Your organization did not provide a Host address and access token. Contact your administrator.");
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
        format!("Connected to managed host {} ({}).", display_name, prov.org_name),
    );
}

/// Runs `POST /v1/me/host` with `client` and connects Desktop to the provisioned Managed Host.
fn spawn_provision(window: &AppWindow, runtime: tokio::runtime::Handle, client: OrgHttpClient) {
    set_managed_busy(window, true);
    window.global::<OrgGovBridge>().set_managed_host_status("Connecting to your assigned Host…".into());
    let id = uuid::Uuid::new_v4();
    let task = runtime.spawn(async move {
        let res = client.provision_my_host().await;
        let _ = slint::invoke_from_event_loop(move || {
            if !is_current(id) { return; }
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            match res {
                Ok(prov) => connect_provisioned_host(&app, &window, prov),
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
    window
        .global::<OrgGovBridge>()
        .set_managed_host_status("Continue in your browser. Pod will connect automatically.".into());

    let id = uuid::Uuid::new_v4();
    let task = runtime.spawn(async move {
        let session_res = async {
            let callback = BrowserCallback::bind().await?;
            let start = client.oidc_start(&callback.redirect_uri()?, &challenge, "Pod Desktop").await?;
            let auth_url = Url::parse(&start.authorization_url)
                .map_err(|_| "The organization returned an invalid sign-in link.".to_owned())?;
            if start.state.trim().is_empty() || auth_url.scheme() != "https" || !auth_url.has_host()
                || !auth_url.username().is_empty() || auth_url.password().is_some()
            {
                return Err("Check your organization’s sign-in address and try again.".to_owned());
            }
            slint::invoke_from_event_loop(move || {
                if is_current(id) {
                    crate::open_link(auth_url.as_str());
                }
            })
                .map_err(|_| "Could not open the browser.".to_owned())?;
            let code = tokio::time::timeout(Duration::from_secs(180), callback.receive(&start.state))
                .await
                .map_err(|_| "Sign-in timed out. Try again.".to_owned())??;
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
                    save_auth_session(&window, session, "Signed in via Organization SSO.");
                    if provision_after {
                        let authed = OrgHttpClient::new(base_url, token);
                        let rt = app.engine.borrow().runtime();
                        spawn_provision(&window, rt, authed);
                    } else {
                        set_managed_busy(&window, false);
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
    let base_url = normalize_org_domain_or_url(raw_domain);
    if base_url.is_empty() {
        set_managed_error(window, "Enter your organization domain or URL (e.g. acme.com).");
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
    window
        .global::<OrgGovBridge>()
        .set_managed_host_status(format!("Discovering organization at {base_url}…").into());

    let client = OrgHttpClient::new(base_url.clone(), "");
    let id = uuid::Uuid::new_v4();
    let task = runtime.spawn(async move {
        let res = client.discover_org().await;
        let _ = slint::invoke_from_event_loop(move || {
            if !is_current(id) { return; }
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            match res {
                Ok(disc) => {
                    apply_discovery(&window, &base_url, &disc);
                    if let Some(token) = existing_token {
                        let authed = OrgHttpClient::new(base_url, token);
                        let rt = app.engine.borrow().runtime();
                        spawn_provision(&window, rt, authed);
                    } else if disc.oidc_enabled {
                        run_oidc_login(&window, base_url, true);
                    } else {
                        set_managed_status(
                            &window,
                            format!(
                                "Discovered {}. Sign in with an invite or owner token, then click Provision My Host.",
                                disc.org_name
                            ),
                        );
                        if window.get_surface() != "organization" {
                            crate::commands::close_overlay(&app, &window);
                            super::open(&app, &window);
                            window.global::<OrgBridge>().set_server_url(base_url.into());
                        }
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
            set_managed_error(&window, "Sign in to your organization first.");
            return;
        }
        spawn_provision(&window, runtime, client);
    });

    gov.on_start_oidc_login(|| {
        let Some(window) = crate::window() else { return };
        let gov = window.global::<OrgGovBridge>();
        if gov.get_managed_host_busy() { return; }
        let raw = gov.get_managed_domain().to_string();
        let target = if !raw.trim().is_empty() {
            normalize_org_domain_or_url(&raw)
        } else {
            org_client::normalize_org_base_url(&window.global::<OrgBridge>().get_server_url())
        };
        if target.is_empty() {
            set_managed_error(&window, "Enter an organization domain or server URL first.");
            return;
        }
        run_oidc_login(&window, target, true);
    });
}
