//! "Add Managed Host" flow (Organization surface & Connection/Host dialog):
//! 1. Normalizes org domain/URL and fetches `GET /.well-known/pod-org.json`
//! 2. Uses existing Org session OR launches OIDC/PKCE loopback sign-in
//! 3. Calls `POST /v1/me/host` to provision the user's assigned Managed Host
//! 4. Connects Desktop to the provisioned Host with `host_mode = "managed"`

use std::io::{Read, Write};
use std::net::TcpListener;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::org_client::{
    self, OrgDiscovery, ProvisionedManagedHost, normalize_org_domain_or_url, pkce_s256_challenge,
};
use clarp_net::org::OrgHttpClient;
use slint::{ComponentHandle, SharedString};
use url::Url;

use crate::{App, AppWindow, ConnectionBridge, OrgBridge, OrgGovBridge, pump_now};

use super::auth::save_auth_session;
use super::{STATE, set_error, set_status};

fn set_managed_busy(window: &AppWindow, busy: bool) {
    window.global::<OrgGovBridge>().set_managed_host_busy(busy);
}

fn set_managed_status(window: &AppWindow, msg: impl Into<String>) {
    let text = msg.into();
    let gov = window.global::<OrgGovBridge>();
    gov.set_managed_host_busy(false);
    gov.set_managed_host_status(text.clone().into());
    set_status(window, text);
}

fn set_managed_error(window: &AppWindow, msg: impl Into<String>) {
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
        if bridge.get_server_url().as_str() != base_url {
            super::console::reset(window);
        }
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
    if prov.host_url.trim().is_empty() {
        // i18n: Organization, team setup has not assigned a computer
        set_managed_error(window, clarp_core::tr!("Ask your team to check which computer is assigned to you."));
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
        // i18n: Organization, starting the connection after selecting a work computer
        clarp_core::tr!("Connecting to {}…", display_name),
    );
}

thread_local! {
    static ASSIGNMENT: std::cell::RefCell<Option<(uuid::Uuid, tokio::task::JoinHandle<()>)>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn cancel_provision(window: &AppWindow) {
    if let Some((_, task)) = ASSIGNMENT.take() {
        task.abort();
        set_managed_busy(window, false);
        window.global::<OrgGovBridge>().set_managed_host_status("".into());
    }
}

/// Only the current assignment may complete. An aborted network task may
/// already have queued a result for the UI when the user signs out.
fn spawn_provision(window: &AppWindow, runtime: tokio::runtime::Handle, client: OrgHttpClient) {
    cancel_provision(window);
    set_managed_busy(window, true);
    // i18n: Organization, waiting for a computer to be assigned
    let waiting = clarp_core::tr!("Getting your work computer ready…");
    window.global::<OrgGovBridge>().set_managed_host_status(waiting.into());
    let id = uuid::Uuid::new_v4();
    let task = runtime.spawn(async move {
        let res = client.provision_my_host().await;
        let _ = slint::invoke_from_event_loop(move || {
            if !ASSIGNMENT.with_borrow(|task| task.as_ref().is_some_and(|(key, _)| *key == id)) {
                return;
            }
            ASSIGNMENT.take();
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            match res {
                Ok(prov) => connect_provisioned_host(&app, &window, prov),
                Err(err) => set_managed_error(&window, err),
            }
        });
    });
    ASSIGNMENT.set(Some((id, task)));
}

/// Waits for a single OAuth/OIDC redirect request on `listener` and extracts `(code, state)`.
fn wait_for_oidc_callback(listener: TcpListener) -> Result<(String, String), String> {
    listener
        .set_nonblocking(false)
        .map_err(|e| format!("Callback listener error: {e}"))?;
    let (mut stream, _) = listener
        .accept()
        .map_err(|e| format!("OIDC callback listener failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = [0u8; 4096];
    let n = stream
        .read(&mut buf)
        .map_err(|e| format!("Could not read OIDC callback request: {e}"))?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let target = req
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let parsed = Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|_| "Malformed OIDC callback URL".to_owned())?;
    let mut code = String::new();
    let mut state = String::new();
    let mut error = String::new();
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = v.into_owned(),
            "state" => state = v.into_owned(),
            "error" => error = v.into_owned(),
            _ => {}
        }
    }
    let body = if !error.is_empty() || code.is_empty() {
        "<html><body><h3>Sign-in was not completed.</h3><p>You can close this tab and return to Pod Desktop.</p></body></html>"
    } else {
        "<html><body><h3>Signed in to Pod.</h3><p>You can close this tab and return to Pod Desktop.</p></body></html>"
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    if !error.is_empty() {
        return Err(format!("Identity provider returned error: {error}"));
    }
    if code.is_empty() || state.is_empty() {
        return Err("OIDC callback did not include authorization code and state.".to_owned());
    }
    Ok((code, state))
}

/// Launches OIDC/PKCE sign-in against `base_url` and, on completion, saves the
/// Org session and automatically calls `POST /v1/me/host` when `provision_after` is true.
pub(super) fn run_oidc_login(window: &AppWindow, base_url: String, provision_after: bool) {
    let Some(app) = crate::app() else { return };
    let runtime = app.engine.borrow().runtime();
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(err) => {
            set_managed_error(window, format!("Could not start local SSO callback listener: {err}"));
            return;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            set_managed_error(window, format!("Could not determine local callback port: {err}"));
            return;
        }
    };
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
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
        // i18n: Organization, user must finish sign-in in the browser
        .set_managed_host_status(clarp_core::tr!("Sign in using your browser, then return to Pod.").into());

    let generation = super::console::epoch();
    runtime.spawn(async move {
        let start = match client.oidc_start(&redirect_uri, &challenge, "Pod Desktop").await {
            Ok(s) => s,
            Err(err) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = crate::window() {
                        set_managed_error(&window, err);
                    }
                });
                return;
            }
        };
        let auth_url = start.authorization_url.clone();
        let expected_state = start.state.clone();
        let _ = slint::invoke_from_event_loop(move || {
            crate::open_link(&auth_url);
        });

        let callback_res = tokio::time::timeout(
            Duration::from_secs(180),
            tokio::task::spawn_blocking(move || wait_for_oidc_callback(listener)),
        )
        .await;

        let (code, state) = match callback_res {
            Ok(Ok(Ok(pair))) => pair,
            Ok(Ok(Err(err))) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = crate::window() {
                        set_managed_error(&window, err);
                    }
                });
                return;
            }
            Ok(Err(_)) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = crate::window() {
                        set_managed_error(&window, "SSO sign-in task was interrupted.");
                    }
                });
                return;
            }
            Err(_) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = crate::window() {
                        set_managed_error(&window, "SSO sign-in timed out. Try again.");
                    }
                });
                return;
            }
        };

        if !expected_state.is_empty() && state != expected_state {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = crate::window() {
                    set_managed_error(&window, "SSO state mismatch; sign-in aborted.");
                }
            });
            return;
        }

        let session_res = client.oidc_callback(&state, &code, &verifier).await;
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            if generation != super::console::epoch() {
                set_managed_busy(&window, false);
                return;
            }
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
}

/// Runs the complete Add Managed Host flow:
/// `GET /.well-known/pod-org.json` -> existing session or OIDC -> `POST /v1/me/host` -> connect.
pub(super) fn run_discover_and_add(window: &AppWindow, raw_domain: &str) {
    if window.global::<OrgGovBridge>().get_managed_host_busy() {
        return;
    }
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
        // i18n: Organization, looking up the company address
        .set_managed_host_status(clarp_core::tr!("Finding your team…").into());

    let client = OrgHttpClient::new(base_url.clone(), "");
    let generation = super::console::epoch();
    runtime.spawn(async move {
        let res = client.discover_org().await;
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
            if generation != super::console::epoch() {
                set_managed_busy(&window, false);
                return;
            }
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
                            // i18n: Organization, invite sign-in after looking up a company address
                            clarp_core::tr!("Found {}. Use your invite to join, then choose Connect my computer.", disc.org_name),
                        );
                        if window.get_surface() != "organization" {
                            crate::commands::close_overlay(&app, &window);
                            super::open(&app, &window);
                            window.global::<OrgBridge>().set_server_url(base_url.into());
                        }
                    }
                }
                // i18n: Organization, failed company address lookup
                Err(_) => set_managed_error(&window, clarp_core::tr!("Check your team’s address and your connection, then try again.")),
            }
        });
    });
}

/// Entrypoint from the Connection / Host dialog (`ConnectionBridge.add-managed-host`).
pub fn add_managed_host_from_connection(app: &Rc<App>, window: &AppWindow, domain: &str) {
    // An invitation pasted into the company address box is still an
    // invitation. Only show it for review, never redeem it on paste.
    if clarp_core::endpoint::is_pairing_link_scheme(domain) {
        let invite = org_client::parse_org_join_link(domain);
        if app.features.borrow().is_command_allowed("organization")
            && !invite.code.is_empty() && invite.code != domain.trim()
        {
            window.global::<crate::HostDownBridge>().invoke_open_invite();
            window.global::<OrgBridge>().set_join_input(domain.trim().into());
        } else {
            // i18n: Connection dialog, a link was pasted in the company address field
            set_managed_error(window, clarp_core::tr!("Enter your company address or use the pairing field for a computer link."));
        }
        return;
    }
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
    gov.on_discover_and_add_managed_host(|domain| {
        if let Some(window) = crate::window() {
            run_discover_and_add(&window, &domain);
        }
    });

    gov.on_provision_managed_host(|| {
        let Some(window) = crate::window() else { return };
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
        let _ = SharedString::new();
        run_oidc_login(&window, target, true);
    });
}
